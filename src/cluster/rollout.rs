//! Leader-coordinated rollouts (#692, decision D10-C; #1776).
//!
//! Every node rolls its own share of an app with the app's `[deploy]`
//! table. If the leader handed a new spec to every node at once, every
//! node would roll at once, and an app with one replica per node would be
//! down everywhere for the length of a replacement. So the leader hands a
//! spec change only to the nodes it has granted a step, and every other
//! node keeps what it runs until its turn.
//!
//! The steps spend one budget for the whole app (#1776): the `max_surge`
//! and `max_unavailable` of its `[deploy]` table, counted across every
//! node, not per node. The leader plans each tick ([`plan_advance`]): it
//! starts a rollout when the app's spec changes (superseding the one in
//! flight), finishes the steps whose nodes report their share healthy,
//! and grants new steps, in node-id order, while the budget lasts. It
//! commits each change to the council's [`AppRollouts`] before any node is
//! handed the spec, so a new leader reads the same steps and the same
//! budget, and carries on rather than granting it again.
//!
//! What a node runs still comes from its reports (which version its
//! placement reconciler last converged on, and whether its instances are
//! healthy). The council holds the plan and the ledger; the reports say how
//! far it got.
//!
//! A drain's moves spend the same budget (#3098). They're replica steps
//! in the same record ([`AppRollouts::relocating`]), planned by
//! [`crate::cluster::drain::plan_steps`] and committed in the same advance
//! ([`rollout_advances`]). [`plan_advance`] counts what they spend before
//! it lets a node take a replica down, and gives no step to a node whose
//! replicas a drain is moving off right now: those reach the new version
//! by moving. The two planners share the ledger, not the ceiling: the
//! rollout's is the table the node rolls with (`DeployConfig::for_app`),
//! the drain's the app's own (`from_spec`).
//!
//! Everything here is pure, so each rule is a unit test.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::config::app::AppSpec;
use crate::council::types::DesiredState;
use crate::meat::deploy_types::{
    AppRollouts, ClusterRollout, DeployConfig, DeployStrategy, NodeStep, RolloutAdvance,
    RolloutBudget, RolloutKind, RolloutOutcome, RolloutSummary, rollout_fingerprint,
    version_fingerprint,
};
use crate::meat::{AppId, NodeId};
use crate::reporting::aggregator::AggregatedState;
use crate::reporting::types::ReportHealthStatus;

/// A node's report that its rollout of an app failed, as its placement
/// reconciler posts it to the leader's `/v1/rollouts/failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolloutFailureReport {
    /// Name of the app.
    pub app_name: String,
    /// Namespace the app belongs to.
    pub namespace: String,
    /// The node whose rollout failed.
    pub node: String,
    /// [`rollout_fingerprint`] of the spec that failed.
    pub fingerprint: String,
    /// What went wrong, as the node's deploy reported it.
    pub reason: String,
}

/// What one node's reports say about its share of an app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeShare {
    /// No instance of the app runs on the node.
    Empty,
    /// The node's reconciler finished deploying this version
    /// ([`rollout_fingerprint`]) and the node runs `healthy` instances of it.
    Converged {
        /// The version the node converged on.
        fingerprint: String,
        /// Every instance it should run is running and healthy.
        healthy: bool,
    },
    /// Instances run, but the node hasn't reported a finished deploy: one is
    /// in flight, failed, or the node's report is missing or stale.
    Unsettled,
}

/// What the leader hands one node for an app.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Release<'a> {
    /// The app's current spec.
    Desired,
    /// The rollout hasn't reached this node: it keeps running the version it
    /// runs. A node with no instance yet starts this spec, the last one that
    /// rolled out everywhere.
    Hold(&'a AppSpec),
    /// The node's report shows nothing of the app: it may take the current
    /// spec, but only as a first placement (it's handed held). A report can
    /// lag a node that has just started its first placement; held, that
    /// node waits for a step rather than rolling outside the budget
    /// (#3081).
    FirstPlacement,
}

/// Why some of an app's nodes may hold rather than take its current spec:
/// the spec they hold on, and whether the current spec's rollout failed.
#[derive(Debug, Clone, PartialEq)]
pub struct RolloutGate<'a> {
    /// [`rollout_fingerprint`] of the current spec.
    pub fingerprint: String,
    /// The current spec's rollout failed.
    pub failed: bool,
    /// The spec a held node is handed.
    pub previous: &'a AppSpec,
}

/// The gate [`plan_release`] applies to `desired`, or `None` when every
/// node gets `desired` whatever the reports say: the council has no earlier
/// fully rolled-out spec, or `desired` is that spec (a scale change), its
/// rollout hasn't failed, and no rollout is in flight. Steady state is
/// `None`, so the leader reads no reports for such an app.
///
/// A rollout in flight gates even a spec that rolled out everywhere before
/// (#1776): applying the old spec again mid-rollout is a rollback, and it
/// spends the same budget as the rollout it replaces. Its held nodes hold
/// on `desired` itself, which a held node only starts as a first placement.
///
/// An app that never released a version is gated the same way only while
/// some node reports a healthy share of another version (#2951): those
/// replicas serve, so the budget bounds how many go at once. A first
/// deploy (every share empty) and a fix over shares that never became
/// healthy have nothing serving to protect, and stay ungated. `shares` are
/// the nodes' shares, as their reports say.
pub fn rollout_gate<'a, 's>(
    desired: &'a AppSpec,
    rollouts: Option<&'a AppRollouts>,
    shares: impl IntoIterator<Item = &'s NodeShare>,
) -> Option<RolloutGate<'a>> {
    let fingerprint = rollout_fingerprint(desired);
    let failed = rollouts
        .and_then(|rollouts| rollouts.failed_for(&fingerprint))
        .is_some();
    // The last rollout that ended may have rolled nodes to a version that
    // never got recorded as released (a release write that failed, or a
    // rollout that ended with no node placed): going back to the released
    // one is then a rollout too.
    let in_flight = rollouts.is_some_and(|rollouts| {
        rollouts.active.is_some()
            || rollouts
                .history
                .last()
                .is_some_and(|ended| ended.fingerprint != fingerprint)
    });
    let last_released = rollouts.and_then(AppRollouts::last_released);
    let previous = last_released.filter(|previous| rollout_fingerprint(previous) != fingerprint);
    let previous = match previous {
        Some(previous) => previous,
        None if failed || in_flight => desired,
        // Never released, but some node serves another version: a stop-first
        // app with one replica per node would otherwise stop them all at
        // once. Its held nodes hold on `desired`, so they keep what they run
        // until the leader grants them a step.
        // Only for an app that never released one: a released app in
        // steady state stays ungated whatever a drifted node runs.
        None if last_released.is_none() && serves_another_version(&fingerprint, shares) => desired,
        // Nothing serves that the next spec would replace: a first deploy,
        // or a fix over replicas that never became healthy, which each node
        // replaces in place (#2951). Gating it would make every first
        // deploy a rollout of its own. Drains (#656) go through this path
        // too.
        None => return None,
    };
    Some(RolloutGate {
        fingerprint,
        failed,
        previous,
    })
}

/// Whether some node reports a healthy share of a version other than
/// `fingerprint`.
fn serves_another_version<'s>(
    fingerprint: &str,
    shares: impl IntoIterator<Item = &'s NodeShare>,
) -> bool {
    shares.into_iter().any(|share| {
        matches!(share, NodeShare::Converged { fingerprint: running, healthy: true }
            if running != fingerprint)
    })
}

/// Whether [`rollout_gate`] could gate `desired` for some reports: the
/// leader reads the app's reports only then. In steady state, a released
/// version and nothing in flight, it can't.
pub fn may_gate(desired: &AppSpec, rollouts: Option<&AppRollouts>) -> bool {
    let never_released = rollouts.and_then(AppRollouts::last_released).is_none();
    never_released || rollout_gate(desired, rollouts, []).is_some()
}

/// Decide, for every node an app is placed on, whether it gets the app's
/// current spec or holds.
///
/// The leader's rollout record decides (#1776): a node gets the current
/// spec when it already runs it, when the leader has granted it a step
/// towards it ([`plan_advance`] grants them, within the rollout's
/// cluster-wide budget), or when it runs nothing of the app yet, since a
/// first placement costs no capacity. Every other node holds. Nothing is
/// gated when the council has no earlier fully rolled-out spec, or the
/// current spec is that spec (a scale change), and no rollout is in flight.
///
/// When the current spec's rollout failed, no node is handed it that isn't
/// already running it: those nodes hold, and the reconciler leaves alone
/// whatever they run. (With no earlier spec to hold them on, they hold on
/// the failed one, which a held node only starts as a first placement.)
pub fn plan_release<'a>(
    desired: &'a AppSpec,
    rollouts: Option<&'a AppRollouts>,
    shares: &BTreeMap<NodeId, NodeShare>,
) -> BTreeMap<NodeId, Release<'a>> {
    let Some(RolloutGate {
        fingerprint,
        failed,
        previous,
    }) = rollout_gate(desired, rollouts, shares.values())
    else {
        return shares
            .keys()
            .map(|node| (node.clone(), Release::Desired))
            .collect();
    };
    let active = rollouts.and_then(|rollouts| rollouts.active.as_ref());
    shares
        .iter()
        .map(|(node, share)| {
            let granted = active
                .and_then(|active| active.in_flight_on(&node.0))
                .is_some_and(|step| step.fingerprint == fingerprint);
            let release = match share {
                NodeShare::Converged {
                    fingerprint: converged,
                    ..
                } if *converged == fingerprint => Release::Desired,
                NodeShare::Empty if !failed => Release::FirstPlacement,
                _ if granted && !failed => Release::Desired,
                _ => Release::Hold(previous),
            };
            (node.clone(), release)
        })
        .collect()
}

/// What the leader knows about one node an app is placed on, as
/// [`plan_advance`] plans from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeProgress {
    /// Replicas of the app the leader placed on the node.
    pub placed: u32,
    /// What the node's reports say about its share.
    pub share: NodeShare,
    /// How many of its instances the node reports healthy.
    pub healthy: u32,
    /// The node's report is fresh. A node the leader hasn't heard from
    /// lately gets no new step.
    pub reported: bool,
    /// A drain is moving the app's replicas off the node right now
    /// (#3098): a replacement is placed, or a replica holds a drain's
    /// step, and the drain hasn't timed out
    /// ([`crate::cluster::drain::nodes_being_emptied`]). It gets no new
    /// step: rolling a replica in place on a node it's about to leave is
    /// wasted work, and its replacement starts the current version on
    /// another node as a first placement. A draining node whose replica
    /// has nowhere to go rolls like any other.
    pub leaving: bool,
    /// The leader has had two reports from the node, a report interval apart,
    /// since it first saw the node's step carried over from a superseded
    /// rollout (#3081). Until
    /// then a carried step doesn't finish: a report sent before the node
    /// picked up its old step still shows the version it ran, which a
    /// rollback re-targets the step at. See [`CarriedReports`].
    pub heard_since_carried: bool,
}

impl NodeProgress {
    /// Replicas placed on the node that aren't running healthy.
    pub fn missing(&self) -> u32 {
        self.placed.saturating_sub(self.healthy)
    }
}

/// A step carried over from a superseded rollout, re-targeted at the new
/// version (the review of #1776, finding 1). The node is handed the new
/// spec at once: one halted half-way through the old version deploys it,
/// and one still rolling the old version rolls again when it's done, inside
/// the same step. The step keeps its grant time, and spends the larger of
/// what it spent and what a step to the new version costs.
fn retarget(
    step: &NodeStep,
    desired: &AppSpec,
    fingerprint: &str,
    nodes: &BTreeMap<NodeId, NodeProgress>,
) -> NodeStep {
    let (surge, unavailable) = nodes
        .get(&NodeId::new(&step.node))
        .map_or((0, 0), |progress| step_cost(desired, progress.placed));
    NodeStep {
        fingerprint: fingerprint.to_string(),
        surge: step.surge.max(surge),
        unavailable: step.unavailable.max(unavailable),
        ..step.clone()
    }
}

/// The cluster-wide budget of a rollout of `spec` (#1776): its `[deploy]`
/// table as the node rolls it ([`DeployConfig::for_app`]), so an app with
/// a managed volume rolls stop-first here too.
pub fn rollout_budget(spec: &AppSpec) -> RolloutBudget {
    let config = DeployConfig::for_app(spec);
    RolloutBudget {
        max_surge: config.max_surge,
        max_unavailable: config.max_unavailable,
    }
}

/// What one node's step of a rollout of `spec` spends, with `placed`
/// replicas on the node: `(surge, unavailable)`.
///
/// A node rolls its share with the app's own `[deploy]` table, so a rolling
/// step spends at most that table's numbers, and never more than its share.
/// A blue-green step stands up the node's whole share beside the old one.
pub fn step_cost(spec: &AppSpec, placed: u32) -> (u32, u32) {
    let config = DeployConfig::for_app(spec);
    match config.strategy {
        DeployStrategy::BlueGreen => (placed, 0),
        DeployStrategy::Rolling => (
            config.max_surge.min(placed),
            config.max_unavailable.min(placed),
        ),
    }
}

/// Plan the leader's next change to one app's rollout record (#1776), or
/// `None` when there's nothing to change.
///
/// - **Start.** When the app's current spec isn't the version the record
///   rolls to, a new rollout starts and supersedes the one in flight. Steps
///   still in flight move over, re-targeted at the new version: a node's
///   deploy can't be stopped halfway, so it finishes what it's doing and
///   rolls on to the new version inside the same step, which spends the
///   new rollout's budget until it finishes. No rollout starts for the
///   version the last one completed with, nor while the version's rollout
///   is marked failed with nothing in flight.
/// - **Finish.** A step finishes when its node reports its share healthy
///   on the step's version, or when the node is no longer placed. Nothing
///   else ends one: a node that runs nothing of the app is mid-way through
///   a stop-first step, or lost its share and starts the current version
///   as a first placement. No clock is read, so two leaders whose clocks
///   disagree plan the same.
/// - **Grant.** Nodes that run something other than the current version,
///   and have reported lately, get a step in node-id order while the
///   budget lasts. The surge in flight never passes `max_surge`, except for
///   one step alone that needs more (a blue-green node). Unavailability
///   counts the replicas already down on every node as well as the steps'
///   own: a node counts the larger of the two. A step that would raise that
///   total past `max_unavailable` waits, so a rollout never takes an app
///   further below its budget than failures already have. When failures
///   alone have spent the budget, a step that adds nothing to them (its
///   node is down by at least what it spends) may still run, but only
///   alone, so a broken replica doesn't wedge the rollout that fixes it.
/// - **Complete.** Once every node runs the current version healthy and no
///   step is in flight, the rollout ends.
///
/// Nothing new is granted while the current version's rollout has failed.
///
/// A drain's or a move's replica steps ([`AppRollouts::relocating`]) spend
/// the same `max_unavailable` (#3098): what they spend is down before any
/// node's step is counted. A node a drain is moving the app off
/// ([`NodeProgress::leaving`]) gets no step while the move is under way,
/// so the rollout completes once its replicas have moved. A draining node
/// whose replica has nowhere to go, or whose drain has timed out, isn't
/// leaving, and rolls where it is.
pub fn plan_advance(
    app_id: &AppId,
    desired: &AppSpec,
    rollouts: Option<&AppRollouts>,
    nodes: &BTreeMap<NodeId, NodeProgress>,
    now_unix_ms: u64,
) -> Option<RolloutAdvance> {
    let gate = rollout_gate(desired, rollouts, nodes.values().map(|node| &node.share))?;
    let fingerprint = gate.fingerprint;
    let empty = AppRollouts::default();
    let record = rollouts.unwrap_or(&empty);
    let mut advance = RolloutAdvance::new(app_id.clone(), record.generation, now_unix_ms);
    let on_target = |progress: &NodeProgress| {
        matches!(&progress.share, NodeShare::Converged { fingerprint: converged, .. }
            if *converged == fingerprint)
    };
    // A rollout with no node placed hasn't reached anywhere: it stays in
    // flight until the app has nodes again.
    let everywhere = !nodes.is_empty()
        && nodes.values().all(|progress| {
            on_target(progress)
                && matches!(progress.share, NodeShare::Converged { healthy: true, .. })
        });
    // Nothing is in flight and there's nothing to start: every node already
    // runs it (the leader is about to record it rolled out); or it's the
    // version the last rollout completed with, and a node is only briefly
    // stale or unhealthy; or its rollout failed (an app whose first version
    // failed has no earlier one to roll to).
    if record.active.is_none() {
        // Unless a node runs another version healthy: then the release
        // record was lost and a node moved on, and only a rollout brings it
        // back (#3082).
        let elsewhere = nodes.values().any(|progress| {
            progress.reported
                && matches!(&progress.share, NodeShare::Converged { fingerprint: other, healthy: true }
                    if *other != fingerprint)
        });
        let completed_last = !elsewhere
            && record.history.last().is_some_and(|ended| {
                ended.outcome == RolloutOutcome::Completed && ended.fingerprint == fingerprint
            });
        if everywhere || completed_last || gate.failed {
            return None;
        }
    }
    // The rollout this advance works on: the one in flight, or a new one.
    let mut rollout = match &record.active {
        Some(active) if active.fingerprint == fingerprint => active.clone(),
        superseded => {
            let rolled_out_before = record
                .released
                .iter()
                .any(|spec| version_fingerprint(spec) == version_fingerprint(desired));
            let start = ClusterRollout {
                id: record.next_rollout_id(),
                fingerprint: fingerprint.clone(),
                image: desired.image.clone(),
                kind: if rolled_out_before {
                    RolloutKind::Rollback
                } else {
                    RolloutKind::Deploy
                },
                budget: rollout_budget(desired),
                started_at_unix_ms: now_unix_ms,
                steps: superseded
                    .iter()
                    .flat_map(|active| active.in_flight())
                    .map(|step| retarget(step, desired, &fingerprint, nodes))
                    .collect(),
                steps_dropped: 0,
                outcome: None,
                finished_at_unix_ms: None,
            };
            advance.start = Some(start.clone());
            start
        }
    };

    // Finish the steps whose nodes are done with them: healthy on the
    // step's version, or no longer placed. Nothing else ends a step. A node
    // rolling stop-first runs nothing for a while, and a node that lost its
    // share starts the current version as a first placement; either way it
    // finishes its step by converging. A step of a failed version waits for
    // the next spec, which re-targets it.
    //
    // A step carried over from a superseded rollout finishes only once the
    // leader has heard from its node twice since it first saw the carried
    // step (#3081), and never in the advance that carries it: the report it
    // holds may predate the node picking up its old step, and show the very
    // version a rollback re-targets the step at.
    let started = rollout.started_at_unix_ms;
    let starting = advance.start.is_some();
    for step in rollout.steps.iter_mut().filter(|step| step.in_flight()) {
        let carried = step.granted_at_unix_ms < started;
        let finished = match nodes.get(&NodeId::new(&step.node)) {
            None => true,
            Some(progress) => {
                (!carried || (progress.heard_since_carried && !starting))
                    && matches!(&progress.share, NodeShare::Converged {
                        fingerprint: converged,
                        healthy: true,
                    } if *converged == step.fingerprint)
            }
        };
        if finished {
            step.finished_at_unix_ms = Some(now_unix_ms);
            advance.finish.push(step.node.clone());
        }
    }

    if rollout.in_flight().next().is_none() && everywhere {
        advance.complete = true;
        return Some(advance);
    }

    if !gate.failed {
        let mut surge_in_flight: u32 = rollout.in_flight().map(|step| step.surge).sum();
        let mut steps_in_flight = rollout.in_flight().count();
        // Per node, what its step spends or what's already down there.
        let mut down: BTreeMap<&NodeId, u32> = nodes
            .iter()
            .map(|(node, progress)| {
                let step = rollout
                    .in_flight_on(&node.0)
                    .map_or(0, |step| step.unavailable);
                (node, step.max(progress.missing()))
            })
            .collect();
        // What a drain's or a move's replica steps spend is down too,
        // wherever those replicas were (#3098). This counts some of it
        // twice, on purpose: a replica a drain stopped early is here as
        // its step, and its replacement, placed and still starting, is
        // `missing` on its own node above. The leader can't pair the two,
        // so it charges both. The rollout may wait a tick or two longer
        // than a perfect ledger would make it; it never takes a replica
        // down early.
        let relocating_down = record
            .relocating
            .iter()
            .fold(0u32, |sum, step| sum.saturating_add(step.unavailable));
        for (node, progress) in nodes {
            let eligible = progress.reported
                && !progress.leaving
                && rollout.in_flight_on(&node.0).is_none()
                && !on_target(progress)
                && progress.share != NodeShare::Empty;
            if !eligible {
                continue;
            }
            let (surge, unavailable) = step_cost(desired, progress.placed);
            let surge_fits = surge_in_flight.saturating_add(surge) <= rollout.budget.max_surge
                || steps_in_flight == 0;
            let down_now = down.values().sum::<u32>().saturating_add(relocating_down);
            let here = down.get(node).copied().unwrap_or(0);
            let down_after = down_now - here + here.max(unavailable);
            // A step that takes down nothing more than is down already may
            // go ahead past the budget, but only alone: a health check that
            // flaps on every node at once mustn't roll them all together.
            let unavailable_fits = down_after <= rollout.budget.max_unavailable
                || (down_after == down_now && steps_in_flight == 0);
            if !(surge_fits && unavailable_fits) {
                continue;
            }
            let step = NodeStep {
                node: node.0.clone(),
                fingerprint: fingerprint.clone(),
                surge,
                unavailable,
                granted_at_unix_ms: now_unix_ms,
                finished_at_unix_ms: None,
            };
            surge_in_flight = surge_in_flight.saturating_add(surge);
            steps_in_flight += 1;
            down.insert(node, here.max(unavailable));
            rollout.steps.push(step.clone());
            advance.grant.push(step);
        }
    }

    (!advance.is_empty()).then_some(advance)
}

/// One event the leader records for a rollout advance it committed
/// (#1776), for `relish events` and the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutEvent {
    /// The node a step event is about; `None` for the rollout as a whole.
    pub node: Option<String>,
    /// What happened, in a sentence.
    pub message: String,
    /// The rollout and step, machine-readable.
    pub details: BTreeMap<String, String>,
}

/// The events between two records of `app_id`'s rollouts the leader has
/// seen committed: `before`, the last it saw, and `after` (#3076).
///
/// Reading them from the committed record, not from the leader's own
/// writes, means an advance whose write timed out but committed later
/// still has its events: the next record the leader reads shows it. Each
/// step is told apart by its node and its grant time.
///
/// When more than one advance commits between two reads (a late commit
/// and the next tick's advance), some events are missing: a step granted
/// and finished in between gets only its finish; a rollout that started
/// and ended in between gets only "started" and "completed"; the steps
/// a superseded rollout finished in between get none, since an ended
/// rollout is kept as a summary; and so does a step trimmed past
/// `ROLLOUT_STEPS_KEPT`. Nor does a new leader's first read, its
/// baseline, have events for what changed before it led. The record, not
/// the events, is the source of truth.
pub fn rollout_events(
    app_id: &AppId,
    before: &AppRollouts,
    after: &AppRollouts,
) -> Vec<RolloutEvent> {
    if before.generation == after.generation {
        return Vec::new();
    }
    let mut events = Vec::new();
    let was = before.active.as_ref();
    let base = |id: u64, kind: &str, fingerprint: &str| {
        BTreeMap::from([
            ("rollout".to_string(), id.to_string()),
            ("event".to_string(), kind.to_string()),
            ("fingerprint".to_string(), fingerprint.to_string()),
        ])
    };
    let ended_before = |id: u64| before.history.iter().any(|ended| ended.id == id);
    let known_before = |id: u64| was.is_some_and(|active| active.id == id) || ended_before(id);
    // A rollout that started since: the active one, or one that already
    // ended (it started and ended between two reads).
    let started: Vec<(u64, String, Option<String>, RolloutKind, RolloutBudget)> = after
        .history
        .iter()
        .filter(|ended| !known_before(ended.id))
        .map(|ended| {
            (
                ended.id,
                ended.fingerprint.clone(),
                ended.image.clone(),
                ended.kind,
                ended.budget,
            )
        })
        .chain(
            after
                .active
                .iter()
                .filter(|active| !known_before(active.id))
                .map(|active| {
                    (
                        active.id,
                        active.fingerprint.clone(),
                        active.image.clone(),
                        active.kind,
                        active.budget,
                    )
                }),
        )
        .collect();
    let mut superseded = was.map(|active| active.id);
    for (id, fingerprint, image, kind, budget) in &started {
        let version = image
            .clone()
            .unwrap_or_else(|| fingerprint.chars().take(12).collect());
        let kind = match kind {
            RolloutKind::Deploy => "deploy",
            RolloutKind::Rollback => "rollback",
        };
        let mut message = format!(
            "rollout {id} of {app_id} started: {kind} to {version}, max_surge {}, max_unavailable {}",
            budget.max_surge, budget.max_unavailable
        );
        let mut details = base(*id, "started", fingerprint);
        details.insert("kind".into(), kind.into());
        if let Some(old) = superseded.take() {
            message.push_str(&format!("; it supersedes rollout {old}"));
            details.insert("supersedes".into(), old.to_string());
        }
        events.push(RolloutEvent {
            node: None,
            message,
            details,
        });
        superseded = Some(*id);
    }
    // Steps, by node and grant time, in the rollout that was in flight and
    // the one in flight now.
    let same_step = |a: &NodeStep, b: &NodeStep| {
        a.node == b.node && a.granted_at_unix_ms == b.granted_at_unix_ms
    };
    let step_before = |step: &NodeStep| {
        was.and_then(|active| active.steps.iter().find(|old| same_step(old, step)))
    };
    let mut finished: Vec<(u64, &str, &str)> = Vec::new();
    let mut granted: Vec<(u64, &NodeStep, &str)> = Vec::new();
    if let Some(now) = &after.active {
        for step in &now.steps {
            let old = step_before(step);
            let carried = step.granted_at_unix_ms < now.started_at_unix_ms;
            if old.is_none() && !carried {
                granted.push((now.id, step, &now.fingerprint));
            }
            if !step.in_flight() && old.is_none_or(|old| old.in_flight()) {
                finished.push((now.id, &step.node, &now.fingerprint));
            }
        }
    }
    // The rollout that was in flight and has completed since: its steps
    // still in flight then finished with it.
    let completed: Vec<&RolloutSummary> = after
        .history
        .iter()
        .filter(|ended| !ended_before(ended.id) && ended.outcome == RolloutOutcome::Completed)
        .collect();
    if let Some(active) = was
        && completed.iter().any(|ended| ended.id == active.id)
    {
        for step in active.in_flight() {
            finished.push((active.id, &step.node, &active.fingerprint));
        }
    }
    for (id, node, fingerprint) in finished {
        let mut details = base(id, "step-finished", fingerprint);
        details.insert("node".into(), node.to_string());
        events.push(RolloutEvent {
            node: Some(node.to_string()),
            message: format!("rollout {id} of {app_id}: {node} finished its step"),
            details,
        });
    }
    for (id, step, fingerprint) in granted {
        let mut details = base(id, "step-granted", fingerprint);
        details.insert("node".into(), step.node.clone());
        details.insert("surge".into(), step.surge.to_string());
        details.insert("unavailable".into(), step.unavailable.to_string());
        events.push(RolloutEvent {
            node: Some(step.node.clone()),
            message: format!(
                "rollout {id} of {app_id}: {} may roll its share (surge {}, unavailable {})",
                step.node, step.surge, step.unavailable
            ),
            details,
        });
    }
    for ended in completed {
        events.push(RolloutEvent {
            node: None,
            message: format!("rollout {} of {app_id} completed on every node", ended.id),
            details: base(ended.id, "completed", &ended.fingerprint),
        });
    }
    events
}

/// The leader's memory of the rollout records it has seen committed, so
/// it can turn each change into events ([`rollout_events`], #3076). It
/// lives in memory only: a new leader's first read is its baseline, and
/// what changed before that has no events from it.
#[derive(Debug, Default)]
pub struct RolloutObserver {
    seen: HashMap<AppId, AppRollouts>,
}

impl RolloutObserver {
    /// The events since the last read, for every app whose record moved.
    /// An app seen for the first time is the baseline: no events.
    pub fn observe(&mut self, desired: &DesiredState) -> Vec<(AppId, RolloutEvent)> {
        self.seen
            .retain(|app_id, _| desired.rollouts.contains_key(app_id));
        let mut events = Vec::new();
        let mut apps: Vec<(&AppId, &AppRollouts)> = desired.rollouts.iter().collect();
        apps.sort_by(|a, b| a.0.cmp(b.0));
        for (app_id, after) in apps {
            match self.seen.get(app_id) {
                Some(before) if before.generation == after.generation => {}
                Some(before) => {
                    events.extend(
                        rollout_events(app_id, before, after)
                            .into_iter()
                            .map(|event| (app_id.clone(), event)),
                    );
                    self.seen.insert(app_id.clone(), after.clone());
                }
                None => {
                    self.seen.insert(app_id.clone(), after.clone());
                }
            }
        }
        events
    }
}

/// One line saying what `advance` changes, for the leader's log.
pub fn describe_advance(advance: &RolloutAdvance) -> String {
    let mut parts = Vec::new();
    if let Some(start) = &advance.start {
        parts.push(format!(
            "rollout {} started ({:?}, max_surge {}, max_unavailable {})",
            start.id, start.kind, start.budget.max_surge, start.budget.max_unavailable
        ));
    }
    if !advance.finish.is_empty() {
        parts.push(format!("finished {}", advance.finish.join(", ")));
    }
    if !advance.grant.is_empty() {
        let steps: Vec<String> = advance
            .grant
            .iter()
            .map(|step| {
                format!(
                    "{} (surge {}, unavailable {})",
                    step.node, step.surge, step.unavailable
                )
            })
            .collect();
        parts.push(format!("granted {}", steps.join(", ")));
    }
    if advance.complete {
        parts.push("completed".to_string());
    }
    if !advance.relocated.is_empty() {
        let ordinals: Vec<String> = advance.relocated.iter().map(u32::to_string).collect();
        parts.push(format!(
            "released the step of replica {}",
            ordinals.join(", ")
        ));
    }
    if !advance.relocate.is_empty() {
        let steps: Vec<String> = advance
            .relocate
            .iter()
            .map(|step| {
                format!(
                    "replica {} may leave {} ({:?}, unavailable {})",
                    step.ordinal, step.from, step.holder, step.unavailable
                )
            })
            .collect();
        parts.push(steps.join(", "));
    }
    format!("rollout of {}: {}", advance.app_id, parts.join("; "))
}

/// The progress of every node `app_id` is placed on, as `reports` tell it
/// as of `now`.
pub fn app_progress(
    desired: &DesiredState,
    reports: &AggregatedState,
    app_id: &AppId,
    now: Instant,
    now_unix_ms: u64,
) -> BTreeMap<NodeId, NodeProgress> {
    let mut placed: BTreeMap<NodeId, u32> = BTreeMap::new();
    for placement in desired.scheduling.get(app_id).into_iter().flatten() {
        *placed.entry(placement.node_id.clone()).or_default() += 1;
    }
    // Only the nodes a drain is really emptying of the app: a daemon's
    // copy, a volume app's replica, a replica with nowhere to go and one
    // on a node whose drain timed out all roll where they are.
    let emptied = crate::cluster::drain::nodes_being_emptied(desired, app_id, now_unix_ms / 1000);
    placed
        .into_iter()
        .map(|(node, count)| {
            let mut progress = node_progress(reports, &node, app_id, count, now);
            progress.leaving = emptied.iter().any(|(emptied, _)| *emptied == node.0);
            (node, progress)
        })
        .collect()
}

/// What the rollout's steps in flight spend of `max_unavailable` once
/// `advance`, planned from `rollouts`, has applied.
pub fn roll_unavailable_after(
    rollouts: Option<&AppRollouts>,
    advance: Option<&RolloutAdvance>,
) -> u32 {
    let Some(advance) = advance else {
        return rollouts.map_or(0, AppRollouts::roll_unavailable_in_flight);
    };
    if advance.complete {
        return 0;
    }
    let carried = match &advance.start {
        Some(start) => start.steps.as_slice(),
        None => rollouts
            .and_then(|rollouts| rollouts.active.as_ref())
            .map(|active| active.steps.as_slice())
            .unwrap_or_default(),
    };
    carried
        .iter()
        .filter(|step| step.in_flight() && !advance.finish.contains(&step.node))
        .chain(&advance.grant)
        .fold(0, |sum, step| sum.saturating_add(step.unavailable))
}

/// Every advance the leader should commit this tick: one per app whose
/// rollout record changes. A stopped app's rollout is left as it is.
///
/// An app's rollout steps and its drain steps go in one advance (#3098):
/// two writes for one app in one tick would refuse each other as stale.
/// The rollout is planned first, and the drain plans against what the
/// rollout spends after it, so the two never grant the same budget in one
/// tick. An app with a replica on a draining node, or a replica step held,
/// is planned even with no rollout to gate.
///
/// `carried` is the leader's own, in-memory note of the reports each node
/// with a carried step has sent since the leader first saw that step
/// (#3081). It reads each report's receive deadline, a monotonic instant on
/// this leader, and when its node collected it, which it compares only with
/// that node's other reports. So no two machines' clocks are compared. A
/// new leader starts it empty, which only delays a carried step's finish by
/// two reports.
pub fn rollout_advances(
    desired: &DesiredState,
    reports: &AggregatedState,
    now: Instant,
    now_unix_ms: u64,
    carried: &mut CarriedReports,
) -> Vec<RolloutAdvance> {
    let in_motion = crate::cluster::drain::apps_in_motion(desired);
    let report_of = |node: &str| {
        let node = NodeId::new(node);
        if !reports.report_is_fresh_at(&node, now) {
            return None;
        }
        Some(Heard {
            received: reports.receive_deadlines.get(&node).copied()?,
            collected: reports.reports.get(&node)?.timestamp,
        })
    };
    carried.retain_apps(|app_id| desired.rollouts.contains_key(app_id));
    let mut advances: Vec<RolloutAdvance> = desired
        .apps
        .iter()
        .filter_map(|(app_id, spec)| {
            let rollouts = desired.rollouts.get(app_id);
            let active = rollouts.and_then(|rollouts| rollouts.active.as_ref());
            carried.observe(app_id, active, report_of);
            let roll = if desired.stopped_apps.contains(app_id) {
                None
            } else {
                // Steady state reads no reports.
                may_gate(spec, rollouts)
                    .then(|| {
                        let mut nodes = app_progress(desired, reports, app_id, now, now_unix_ms);
                        if let Some(active) = active {
                            for (node, progress) in nodes.iter_mut() {
                                progress.heard_since_carried =
                                    carried.confirmed(app_id, active.id, &node.0);
                            }
                        }
                        plan_advance(app_id, spec, rollouts, &nodes, now_unix_ms)
                    })
                    .flatten()
            };
            if !in_motion.contains(app_id) {
                return roll;
            }
            let steps = crate::cluster::drain::plan_steps(
                desired,
                reports,
                app_id,
                spec,
                roll_unavailable_after(rollouts, roll.as_ref()),
                now,
                now_unix_ms,
            );
            if steps.is_empty() {
                return roll;
            }
            let generation = rollouts.map_or(0, |rollouts| rollouts.generation);
            let mut advance = roll
                .unwrap_or_else(|| RolloutAdvance::new(app_id.clone(), generation, now_unix_ms));
            advance.relocate = steps.relocate;
            advance.relocated = steps.relocated;
            Some(advance)
        })
        .collect();
    advances.sort_by(|a, b| a.app_id.cmp(&b.app_id));
    advances
}

/// Why a rollout waits on a node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RolloutWaitReason {
    /// The node holds a step and is out of the cluster (#3082).
    #[default]
    NodeAbsent,
    /// A drain is moving the app's replicas off the node (#3098), so the
    /// rollout gives it no step: they reach the new version by moving.
    Drain,
    /// A reason this release doesn't know, from a leader on a later one. A
    /// reader can't say what ends the wait, and never advises retiring the
    /// node.
    #[serde(other)]
    Unknown,
}

impl RolloutWaitReason {
    fn is_node_absent(&self) -> bool {
        *self == Self::NodeAbsent
    }
}

/// A node an app's rollout waits on. Out of the cluster and holding a
/// step (#3082): it holds its part of the budget until the node comes
/// back, or leaves the placement (`relish decommission-node`). Or being
/// drained (#3098): the rollout completes once its replicas have moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutWait {
    /// The node the rollout waits on.
    pub node: String,
    /// The rollout.
    pub rollout: u64,
    /// When the leader granted the node's step, or when the node's drain
    /// started, in milliseconds since the Unix epoch.
    pub granted_at_unix_ms: u64,
    /// Why it waits.
    #[serde(default, skip_serializing_if = "RolloutWaitReason::is_node_absent")]
    pub reason: RolloutWaitReason,
    /// For a drain, the id of the OS rollout that owns it (#661): that
    /// rollout ends the drain, not `relish uncordon`. `None` for an
    /// operator's drain and for an absent node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_rollout: Option<String>,
}

/// Everything `app_id`'s rollout in flight waits on: the steps held by
/// nodes that aren't in `live` ([`steps_waiting_on_absent_nodes`]), and
/// the nodes a drain is moving the app off at `now_unix_secs`, which get
/// no step until the move is done.
pub fn rollout_waits(
    desired: &DesiredState,
    app_id: &AppId,
    live: &std::collections::HashSet<String>,
    now_unix_secs: u64,
) -> Vec<RolloutWait> {
    let rollouts = desired.rollouts.get(app_id);
    let mut waits = steps_waiting_on_absent_nodes(rollouts, live);
    if let Some(active) = rollouts.and_then(|rollouts| rollouts.active.as_ref()) {
        let emptied = crate::cluster::drain::nodes_being_emptied(desired, app_id, now_unix_secs);
        waits.extend(emptied.into_iter().map(|(node, started)| {
            RolloutWait {
                os_rollout: desired
                    .drains
                    .get(&node)
                    .and_then(|record| match &record.owner {
                        crate::cluster::drain::DrainOwner::Operator => None,
                        crate::cluster::drain::DrainOwner::OsRollout { rollout_id } => {
                            Some(rollout_id.clone())
                        }
                    }),
                node,
                rollout: active.id,
                granted_at_unix_ms: started.saturating_mul(1000),
                reason: RolloutWaitReason::Drain,
            }
        }));
    }
    waits
}

/// The steps in flight of `rollouts`' active rollout whose nodes aren't in
/// `live`, the members the cluster counts alive.
pub fn steps_waiting_on_absent_nodes(
    rollouts: Option<&AppRollouts>,
    live: &std::collections::HashSet<String>,
) -> Vec<RolloutWait> {
    let Some(active) = rollouts.and_then(|rollouts| rollouts.active.as_ref()) else {
        return Vec::new();
    };
    active
        .in_flight()
        .filter(|step| !live.contains(&step.node))
        .map(|step| RolloutWait {
            node: step.node.clone(),
            rollout: active.id,
            granted_at_unix_ms: step.granted_at_unix_ms,
            reason: RolloutWaitReason::NodeAbsent,
            os_rollout: None,
        })
        .collect()
}

/// One report as evidence: when it reached this leader, and when its node
/// collected it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heard {
    /// The report's receive deadline on this leader, a monotonic instant.
    /// Every deadline is the same time after its receipt, so two of them
    /// are as far apart as the receipts.
    pub received: Instant,
    /// When the node collected what the report says, by the node's own
    /// clock. Only ever compared with another report of the same node.
    pub collected: SystemTime,
}

/// The leader's note of the reports each node with a carried step has
/// sent since the leader first saw that step (#3081).
///
/// It lives only in the leader's memory. A step carried over from a
/// superseded rollout counts as confirmed once two reports newer than the
/// one the leader held when it first saw the step have arrived, the second
/// one `spacing` after the first. The first may have been on its way when
/// the step began. The second was sent after the leader had the first, so
/// after the leader saw the step; and the spacing gives an older placement
/// answer, which may still have been on its way to the node, time to be
/// acted on.
///
/// Reports used to come only on a timer, which spaced them by itself. Now
/// that a node also reports when it has news (#3374), two can come within a
/// moment of each other, so the leader checks. It asks for the spacing on
/// both clocks: on its own between the receipts, and on the node's between
/// the collections, so a report held up on the way isn't taken for a later
/// one, and neither is an old state that a busy node sent again.
#[derive(Debug, Clone)]
pub struct CarriedReports {
    spacing: Duration,
    watched: HashMap<(AppId, String), CarriedWatch>,
}

#[derive(Debug, Clone)]
struct CarriedWatch {
    rollout: u64,
    /// The report the leader held when it first saw the step.
    held: Option<Heard>,
    /// The first newer one.
    first: Option<Heard>,
    confirmed: bool,
}

impl Default for CarriedReports {
    /// Spaced for nodes that report at the default interval.
    fn default() -> Self {
        Self::for_report_interval(Duration::from_secs(
            crate::config::node::ReportingTreeSection::default().report_interval_secs,
        ))
    }
}

impl CarriedReports {
    /// For nodes whose timers fire every `report_interval`. The reports must
    /// be nine tenths of that apart, so that two ticks count even when the
    /// second fires a little early after a late first one.
    pub fn for_report_interval(report_interval: Duration) -> Self {
        Self {
            spacing: report_interval * 9 / 10,
            watched: HashMap::new(),
        }
    }

    /// Watch every carried step in flight in `active`, `app_id`'s rollout,
    /// and take note of the latest report `report_of` gives for each node,
    /// `None` without a fresh one. Steps that ended stop being watched.
    pub fn observe(
        &mut self,
        app_id: &AppId,
        active: Option<&ClusterRollout>,
        report_of: impl Fn(&str) -> Option<Heard>,
    ) {
        let carried: Vec<(u64, &str)> = active
            .into_iter()
            .flat_map(|active| {
                active
                    .in_flight()
                    .filter(move |step| step.granted_at_unix_ms < active.started_at_unix_ms)
                    .map(move |step| (active.id, step.node.as_str()))
            })
            .collect();
        self.watched.retain(|(app, node), watch| {
            app != app_id
                || carried
                    .iter()
                    .any(|(rollout, carried)| *rollout == watch.rollout && carried == node)
        });
        for (rollout, node) in carried {
            let key = (app_id.clone(), node.to_string());
            let latest = report_of(node);
            match self.watched.get_mut(&key) {
                Some(watch) if watch.rollout == rollout => {
                    if let Some(latest) = latest {
                        watch.note(latest, self.spacing);
                    }
                }
                _ => {
                    self.watched.insert(
                        key,
                        CarriedWatch {
                            rollout,
                            held: latest,
                            first: None,
                            confirmed: false,
                        },
                    );
                }
            }
        }
    }

    /// Whether `node`'s carried step in rollout `rollout` of `app_id` has
    /// had the two reports it needs since the leader first saw it.
    pub fn confirmed(&self, app_id: &AppId, rollout: u64, node: &str) -> bool {
        self.watched
            .get(&(app_id.clone(), node.to_string()))
            .is_some_and(|watch| watch.rollout == rollout && watch.confirmed)
    }

    /// Forget the apps `keep` says no.
    pub fn retain_apps(&mut self, keep: impl Fn(&AppId) -> bool) {
        self.watched.retain(|(app, _), _| keep(app));
    }
}

impl CarriedWatch {
    fn note(&mut self, latest: Heard, spacing: Duration) {
        if self
            .held
            .is_some_and(|held| latest.received <= held.received)
        {
            return;
        }
        match self.first {
            None => self.first = Some(latest),
            Some(first) => match latest.collected.duration_since(first.collected) {
                // The node's clock was set back: count from here instead.
                Err(_) => self.first = Some(latest),
                Ok(collected_apart) => {
                    let received_apart = latest.received.saturating_duration_since(first.received);
                    self.confirmed |= received_apart >= spacing && collected_apart >= spacing;
                }
            },
        }
    }
}

/// What `reports` say about `node`'s share of `app_id`, with `placed`
/// replicas placed there, as of `now`.
pub fn node_progress(
    reports: &AggregatedState,
    node: &NodeId,
    app_id: &AppId,
    placed: u32,
    now: Instant,
) -> NodeProgress {
    let share = node_share(reports, node, app_id, placed as usize, now);
    let fresh = reports
        .reports
        .get(node)
        .filter(|_| reports.report_is_fresh_at(node, now));
    let healthy = fresh.map_or(0, |report| {
        report
            .running_apps
            .iter()
            .filter(|app| app.app_name == app_id.name && app.namespace == app_id.namespace)
            .filter(|app| app.health_status == ReportHealthStatus::Healthy)
            .count()
    });
    NodeProgress {
        placed,
        share,
        healthy: u32::try_from(healthy).unwrap_or(u32::MAX),
        reported: fresh.is_some(),
        leaving: false,
        heard_since_carried: false,
    }
}

/// What `reports` say about `node`'s share of `app_id`, which the leader
/// placed `placed` replicas of there, judging the report's freshness as of
/// `now`.
pub fn node_share(
    reports: &AggregatedState,
    node: &NodeId,
    app_id: &AppId,
    placed: usize,
    now: Instant,
) -> NodeShare {
    let Some(report) = reports
        .reports
        .get(node)
        .filter(|_| reports.report_is_fresh_at(node, now))
    else {
        return NodeShare::Unsettled;
    };
    let instances: Vec<_> = report
        .running_apps
        .iter()
        .filter(|app| app.app_name == app_id.name && app.namespace == app_id.namespace)
        .collect();
    let converged = report
        .rollouts
        .iter()
        .find(|rollout| rollout.app_name == app_id.name && rollout.namespace == app_id.namespace);
    match converged {
        Some(rollout) => NodeShare::Converged {
            fingerprint: rollout.fingerprint.clone(),
            healthy: instances.len() == placed
                && instances
                    .iter()
                    .all(|app| app.health_status == ReportHealthStatus::Healthy),
        },
        None if instances.is_empty() => NodeShare::Empty,
        None => NodeShare::Unsettled,
    }
}

/// Every node `app_id` is placed on, with its share as `reports` tell it
/// as of `now`.
pub fn app_shares(
    desired: &DesiredState,
    reports: &AggregatedState,
    app_id: &AppId,
    now: Instant,
) -> BTreeMap<NodeId, NodeShare> {
    let mut placed: BTreeMap<NodeId, usize> = BTreeMap::new();
    for placement in desired.scheduling.get(app_id).into_iter().flatten() {
        *placed.entry(placement.node_id.clone()).or_default() += 1;
    }
    placed
        .into_iter()
        .map(|(node, count)| {
            let share = node_share(reports, &node, app_id, count, now);
            (node, share)
        })
        .collect()
}

/// Whether `spec` is the newest spec in `rollouts` that finished rolling
/// out healthy on every node: the leader has committed its
/// `RolloutReleased`. A new app is not, until its first rollout finishes;
/// a scale change keeps the version, so it stays rolled out.
pub fn is_rolled_out(spec: &AppSpec, rollouts: Option<&AppRollouts>) -> bool {
    rollouts
        .and_then(AppRollouts::last_released)
        .is_some_and(|last| rollout_fingerprint(last) == rollout_fingerprint(spec))
}

/// The apps whose current spec now runs healthy on every node they're
/// placed on and isn't yet their newest rollback target: the leader
/// commits a `RolloutReleased` for each.
pub fn newly_released(desired: &DesiredState, reports: &AggregatedState) -> Vec<(AppId, AppSpec)> {
    let now = Instant::now();
    let mut released: Vec<(AppId, AppSpec)> = desired
        .apps
        .iter()
        .filter(|(app_id, _)| !desired.stopped_apps.contains(*app_id))
        .filter_map(|(app_id, spec)| {
            if is_rolled_out(spec, desired.rollouts.get(app_id)) {
                return None;
            }
            let fingerprint = rollout_fingerprint(spec);
            let shares = app_shares(desired, reports, app_id, now);
            let everywhere = !shares.is_empty()
                && shares.values().all(|share| {
                    matches!(share, NodeShare::Converged { fingerprint: converged, healthy: true }
                        if *converged == fingerprint)
                });
            everywhere.then(|| (app_id.clone(), spec.clone()))
        })
        .collect();
    released.sort_by(|a, b| a.0.cmp(&b.0));
    released
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::deploy_types::{ReplicaStep, RolloutFailure, StepHolder};
    use proptest::prelude::*;

    fn spec(image: &str) -> AppSpec {
        toml::from_str(&format!("image = {image:?}\nreplicas = 3\n")).unwrap()
    }

    /// A spec with its own `[deploy]` budget.
    fn budgeted(image: &str, max_surge: u32, max_unavailable: u32) -> AppSpec {
        toml::from_str(&format!(
            "image = {image:?}\nreplicas = 3\n[deploy]\nmax_surge = {max_surge}\n\
             max_unavailable = {max_unavailable}\n"
        ))
        .unwrap()
    }

    /// A spec that lives for the whole test, for plans that borrow it.
    fn leaked(image: &str) -> &'static AppSpec {
        Box::leak(Box::new(spec(image)))
    }

    fn node(name: &str) -> NodeId {
        NodeId::new(name)
    }

    fn app() -> AppId {
        AppId::new("web", "default")
    }

    fn on(image: &str, healthy: bool) -> NodeShare {
        on_spec(&spec(image), healthy)
    }

    fn on_spec(spec: &AppSpec, healthy: bool) -> NodeShare {
        NodeShare::Converged {
            fingerprint: rollout_fingerprint(spec),
            healthy,
        }
    }

    fn released(images: &[&str]) -> AppRollouts {
        let mut rollouts = AppRollouts::default();
        for image in images {
            rollouts.release(&spec(image));
        }
        rollouts
    }

    fn shares(entries: &[(&str, NodeShare)]) -> BTreeMap<NodeId, NodeShare> {
        entries
            .iter()
            .map(|(name, share)| (node(name), share.clone()))
            .collect()
    }

    /// One replica per node, each reported, healthy when its share says so.
    fn progress(entries: &[(&str, NodeShare)]) -> BTreeMap<NodeId, NodeProgress> {
        entries
            .iter()
            .map(|(name, share)| {
                let healthy = match share {
                    NodeShare::Converged { healthy, .. } => u32::from(*healthy),
                    _ => 0,
                };
                (
                    node(name),
                    NodeProgress {
                        placed: 1,
                        share: share.clone(),
                        healthy,
                        reported: true,
                        leaving: false,
                        heard_since_carried: true,
                    },
                )
            })
            .collect()
    }

    /// The leader's tick: plan an advance for `desired` and commit it to
    /// `rollouts` as the state machine would. Returns what it committed.
    fn tick(
        desired: &AppSpec,
        rollouts: &mut AppRollouts,
        nodes: &BTreeMap<NodeId, NodeProgress>,
        now: u64,
    ) -> Option<RolloutAdvance> {
        let advance = plan_advance(&app(), desired, Some(rollouts), nodes, now)?;
        rollouts
            .advance(&advance, &rollout_fingerprint(desired))
            .expect("the council applies the leader's own advance");
        Some(advance)
    }

    /// Which nodes get the desired spec, in node order.
    fn desired_nodes(plan: &BTreeMap<NodeId, Release<'_>>) -> Vec<String> {
        plan.iter()
            .filter(|(_, release)| matches!(release, Release::Desired | Release::FirstPlacement))
            .map(|(node, _)| node.0.clone())
            .collect()
    }

    fn release_after_tick(
        desired: &AppSpec,
        rollouts: &mut AppRollouts,
        entries: &[(&str, NodeShare)],
        now: u64,
    ) -> Vec<String> {
        tick(desired, rollouts, &progress(entries), now);
        desired_nodes(&plan_release(desired, Some(rollouts), &shares(entries)))
    }

    #[test]
    fn nothing_is_handed_out_before_the_leader_grants_a_step() {
        // The spec changed, but the leader hasn't committed a step yet:
        // every node holds on the last rolled-out spec.
        let rollouts = released(&["web:v1"]);
        let v1 = spec("web:v1");
        let plan = plan_release(
            leaked("web:v2"),
            Some(&rollouts),
            &shares(&[
                ("node-1", on("web:v1", true)),
                ("node-2", on("web:v1", true)),
            ]),
        );
        assert_eq!(desired_nodes(&plan), Vec::<String>::new());
        assert_eq!(plan[&node("node-1")], Release::Hold(&v1));
    }

    #[test]
    fn the_default_budget_rolls_one_node_at_a_time() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let all_v1 = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
        ];
        assert_eq!(
            release_after_tick(&v2, &mut rollouts, &all_v1, 1),
            ["node-1"]
        );
        let active = rollouts.active.as_ref().unwrap();
        assert_eq!(active.kind, RolloutKind::Deploy);
        assert_eq!(
            active.budget,
            RolloutBudget {
                max_surge: 1,
                max_unavailable: 0
            }
        );
        // Until node-1 is healthy on v2, nobody else is granted a step, and
        // the same tick again grants nothing twice.
        let rolling = [
            ("node-1", on("web:v2", false)),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
        ];
        assert_eq!(
            release_after_tick(&v2, &mut rollouts, &rolling, 2),
            ["node-1"]
        );
        assert_eq!(rollouts.active.as_ref().unwrap().steps.len(), 1);
        // Healthy now: its step finishes and node-2's begins.
        let next = [
            ("node-1", on("web:v2", true)),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
        ];
        assert_eq!(
            release_after_tick(&v2, &mut rollouts, &next, 3),
            ["node-1", "node-2"]
        );
    }

    #[test]
    fn a_larger_budget_rolls_several_nodes_at_once() {
        let mut rollouts = released(&["web:v1"]);
        let v1 = budgeted("web:v1", 2, 1);
        rollouts.release(&v1);
        let v2 = budgeted("web:v2", 2, 1);
        let nodes: Vec<(&str, NodeShare)> = ["node-1", "node-2", "node-3", "node-4"]
            .into_iter()
            .map(|name| (name, on_spec(&v1, true)))
            .collect();
        // One replica per node: each step spends one surge and one
        // unavailable, so the unavailable budget of 1 allows one node.
        let granted = release_after_tick(&v2, &mut rollouts, &nodes, 1);
        assert_eq!(granted, ["node-1"]);
        let mut rollouts = released(&["web:v1"]);
        let wide = budgeted("web:v1", 3, 3);
        rollouts.release(&wide);
        let v2 = budgeted("web:v2", 3, 3);
        let nodes: Vec<(&str, NodeShare)> = ["node-1", "node-2", "node-3", "node-4"]
            .into_iter()
            .map(|name| (name, on_spec(&wide, true)))
            .collect();
        assert_eq!(
            release_after_tick(&v2, &mut rollouts, &nodes, 1),
            ["node-1", "node-2", "node-3"]
        );
    }

    #[test]
    fn a_new_leader_carries_on_from_the_councils_record() {
        // The old leader granted node-1 a step and committed it. A new
        // leader, with nothing but the council's record and fresh reports
        // that don't show node-1's deploy yet, grants nothing more: the
        // budget is spent until node-1 reports.
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let all_v1 = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        tick(&v2, &mut rollouts, &progress(&all_v1), 1);
        let committed = rollouts.clone();
        // The new leader plans from the same committed record.
        assert_eq!(
            plan_advance(&app(), &v2, Some(&committed), &progress(&all_v1), 2),
            None
        );
        let plan = plan_release(&v2, Some(&committed), &shares(&all_v1));
        assert_eq!(desired_nodes(&plan), ["node-1"]);
    }

    #[test]
    fn a_node_rolling_stop_first_keeps_its_step_while_it_runs_nothing() {
        // A stop-first step retires the old replica before the new one
        // starts, so for a while the node reports nothing of the app. That
        // isn't the end of its step: the next node waits.
        let v1 = budgeted("web:v1", 0, 1);
        let v2 = budgeted("web:v2", 0, 1);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let start = [
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, true)),
        ];
        tick(&v2, &mut rollouts, &progress(&start), 1);
        let stopping = [("node-1", NodeShare::Empty), ("node-2", on_spec(&v1, true))];
        assert_eq!(
            plan_advance(&app(), &v2, Some(&rollouts), &progress(&stopping), 2),
            None
        );
        let done = [
            ("node-1", on_spec(&v2, true)),
            ("node-2", on_spec(&v1, true)),
        ];
        let advance = tick(&v2, &mut rollouts, &progress(&done), 3).unwrap();
        assert_eq!(advance.finish, ["node-1"]);
        assert_eq!(advance.grant[0].node, "node-2");
    }

    #[test]
    fn a_node_the_leader_has_not_heard_from_gets_no_step() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let mut nodes = progress(&[
            ("node-1", NodeShare::Unsettled),
            ("node-2", on("web:v1", true)),
        ]);
        nodes.get_mut(&node("node-1")).unwrap().reported = false;
        tick(&v2, &mut rollouts, &nodes, 1);
        let active = rollouts.active.as_ref().unwrap();
        assert_eq!(
            active
                .in_flight()
                .map(|step| step.node.as_str())
                .collect::<Vec<_>>(),
            ["node-2"]
        );
    }

    #[test]
    fn first_placement_is_not_gated() {
        // A brand-new app has no fully rolled-out spec: every node starts.
        let fresh = plan_release(
            leaked("web:v1"),
            None,
            &shares(&[("node-1", NodeShare::Empty), ("node-2", NodeShare::Empty)]),
        );
        assert_eq!(desired_nodes(&fresh), ["node-1", "node-2"]);
        // A node that gains its first replica mid-rollout starts the new
        // spec without a step: it takes no capacity away.
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let midway = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
            ("node-3", NodeShare::Empty),
        ];
        assert_eq!(
            release_after_tick(&v2, &mut rollouts, &midway, 1),
            ["node-1", "node-3"]
        );
        // As a first placement only: if its report lags a replica it has
        // just started, it waits for a step (#3081).
        let plan = plan_release(&v2, Some(&rollouts), &shares(&midway));
        assert_eq!(plan[&node("node-3")], Release::FirstPlacement);
        // A scale change keeps the version, so it isn't gated either.
        let rollouts = released(&["web:v1"]);
        let mut scaled = spec("web:v1");
        scaled.replicas = crate::config::Replicas::Fixed(5);
        let scale = plan_release(
            &scaled,
            Some(&rollouts),
            &shares(&[
                ("node-1", on("web:v1", true)),
                ("node-2", on("web:v1", false)),
                ("node-3", NodeShare::Empty),
            ]),
        );
        assert_eq!(desired_nodes(&scale), ["node-1", "node-2", "node-3"]);
        assert_eq!(
            plan_advance(&app(), &scaled, Some(&rollouts), &BTreeMap::new(), 1),
            None
        );
    }

    #[test]
    fn rollout_failed_stops_new_steps() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let start = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
            ("node-4", NodeShare::Empty),
        ];
        tick(&v2, &mut rollouts, &progress(&start), 1);
        rollouts.failed = Some(RolloutFailure {
            fingerprint: rollout_fingerprint(&v2),
            node: "node-1".into(),
            reason: "health check failed".into(),
            at_unix_ms: 2,
        });
        let v1 = spec("web:v1");
        let after = [
            ("node-1", NodeShare::Unsettled),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
            ("node-4", NodeShare::Empty),
        ];
        // No step is granted, and nobody is handed v2, not even a node
        // placing its first replica.
        assert_eq!(
            plan_advance(&app(), &v2, Some(&rollouts), &progress(&after), 3),
            None
        );
        let plan = plan_release(&v2, Some(&rollouts), &shares(&after));
        assert_eq!(desired_nodes(&plan), Vec::<String>::new());
        for held in ["node-1", "node-2", "node-3", "node-4"] {
            assert_eq!(plan[&node(held)], Release::Hold(&v1), "{held}");
        }
        // node-1 rolled back. Its step waits for the next spec, which
        // re-targets it: it doesn't end on the old version.
        let rolled_back = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
            ("node-4", NodeShare::Empty),
        ];
        assert_eq!(
            plan_advance(
                &app(),
                &v2,
                Some(&rollouts),
                &progress(&rolled_back),
                1_000_000
            ),
            None
        );
    }

    #[test]
    fn a_newer_spec_supersedes_the_rollout_in_flight() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let v3 = spec("web:v3");
        let all_v1 = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        tick(&v2, &mut rollouts, &progress(&all_v1), 1);
        // v3 is applied while node-1 rolls to v2. The v2 rollout ends
        // superseded; node-1's step moves to the v3 rollout and spends its
        // budget, so node-2 waits, and node-1 isn't handed v3 mid-step.
        let midway = [
            ("node-1", NodeShare::Unsettled),
            ("node-2", on("web:v1", true)),
        ];
        let advance = tick(&v3, &mut rollouts, &progress(&midway), 2).unwrap();
        assert!(advance.start.is_some());
        assert!(advance.grant.is_empty());
        assert_eq!(rollouts.history.len(), 1);
        assert_eq!(rollouts.history[0].outcome, RolloutOutcome::Superseded);
        let active = rollouts.active.as_ref().unwrap();
        assert_eq!(active.id, 2);
        // node-1's step moves over, re-targeted at v3 and keeping its grant
        // time: node-1 is handed v3, and rolls on to it once v2 is done.
        let carried = active.in_flight_on("node-1").unwrap();
        assert_eq!(carried.fingerprint, rollout_fingerprint(&v3));
        assert_eq!(carried.granted_at_unix_ms, 1);
        let plan = plan_release(&v3, Some(&rollouts), &shares(&midway));
        assert_eq!(desired_nodes(&plan), ["node-1"]);
        // node-1 finishing v2 doesn't end the step: v3 does.
        let done = [
            ("node-1", on("web:v2", true)),
            ("node-2", on("web:v1", true)),
        ];
        assert_eq!(
            plan_advance(&app(), &v3, Some(&rollouts), &progress(&done), 3),
            None
        );
        // And it ends on v3 everywhere.
        for (now, shares) in (4..).zip([
            [
                ("node-1", on("web:v3", true)),
                ("node-2", on("web:v1", true)),
            ],
            [
                ("node-1", on("web:v3", true)),
                ("node-2", on("web:v3", true)),
            ],
            [
                ("node-1", on("web:v3", true)),
                ("node-2", on("web:v3", true)),
            ],
        ]) {
            tick(&v3, &mut rollouts, &progress(&shares), now);
        }
        assert_eq!(rollouts.active, None);
        let last = rollouts.history.last().unwrap();
        assert_eq!(last.outcome, RolloutOutcome::Completed);
        assert_eq!(last.fingerprint, rollout_fingerprint(&v3));
    }

    #[test]
    fn a_rollback_mid_rollout_spends_the_same_budget() {
        // v2 is rolling out (node-1 done, node-2 mid-step) when the
        // operator applies v1 again. v1 rolled out everywhere before, but
        // nodes on v2 come back one budgeted step at a time, not all at once.
        let mut rollouts = released(&["web:v1"]);
        let v1 = spec("web:v1");
        let v2 = spec("web:v2");
        tick(
            &v2,
            &mut rollouts,
            &progress(&[
                ("node-1", on("web:v1", true)),
                ("node-2", on("web:v1", true)),
                ("node-3", on("web:v1", true)),
            ]),
            1,
        );
        let mixed = [
            ("node-1", on("web:v2", true)),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
        ];
        tick(&v2, &mut rollouts, &progress(&mixed), 2);
        let mixed = [
            ("node-1", on("web:v2", true)),
            ("node-2", NodeShare::Unsettled),
            ("node-3", on("web:v1", true)),
        ];
        // node-3 already runs v1. node-2's step is carried over, re-targeted
        // at v1, so node-2 is handed v1; it spends the one surge, so node-1
        // waits for it.
        let granted = release_after_tick(&v1, &mut rollouts, &mixed, 3);
        assert_eq!(granted, ["node-2", "node-3"]);
        let active = rollouts.active.as_ref().unwrap();
        assert_eq!(active.kind, RolloutKind::Rollback);
        let carried: Vec<_> = active.in_flight().map(|step| step.node.as_str()).collect();
        assert_eq!(carried, ["node-2"]);
        // node-2 finishing v2 isn't enough; back on v1, its step ends and
        // node-1 rolls back.
        let half = [
            ("node-1", on("web:v2", true)),
            ("node-2", on("web:v2", true)),
            ("node-3", on("web:v1", true)),
        ];
        assert_eq!(
            release_after_tick(&v1, &mut rollouts, &half, 4),
            ["node-2", "node-3"]
        );
        let settled = [
            ("node-1", on("web:v2", true)),
            ("node-2", on("web:v1", true)),
            ("node-3", on("web:v1", true)),
        ];
        let granted = release_after_tick(&v1, &mut rollouts, &settled, 5);
        assert_eq!(granted, ["node-1", "node-2", "node-3"]);
    }

    #[test]
    fn replicas_already_down_count_against_max_unavailable() {
        // A stop-first app (no surge, one unavailable). node-3 has lost a
        // replica, so the budget is spent: node-1 can't take another down.
        let v1 = budgeted("web:v1", 0, 1);
        let v2 = budgeted("web:v2", 0, 1);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let mut nodes = progress(&[
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, true)),
            ("node-3", on_spec(&v1, false)),
        ]);
        nodes.get_mut(&node("node-3")).unwrap().healthy = 0;
        tick(&v2, &mut rollouts, &nodes, 1);
        // node-3's step takes down nothing that isn't down already, so it
        // goes ahead; node-1 and node-2 wait.
        let active = rollouts.active.as_ref().unwrap();
        assert_eq!(
            active
                .in_flight()
                .map(|step| step.node.as_str())
                .collect::<Vec<_>>(),
            ["node-3"]
        );
    }

    #[test]
    fn a_failed_step_over_never_healthy_replicas_stops_the_rollout() {
        // #2951 review: node-1's v1 replica never became healthy, so its
        // step replaces it in place. v2 fails there too, and the node
        // reports the rollout failure, so the leader marks v2: no more steps,
        // and the nodes that serve v1 keep it.
        let v1 = budgeted("web:v1", 1, 0);
        let v2 = budgeted("web:v2", 1, 0);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let nodes = progress(&[
            ("node-1", on_spec(&v1, false)),
            ("node-2", on_spec(&v1, true)),
            ("node-3", on_spec(&v1, true)),
        ]);
        let advance = tick(&v2, &mut rollouts, &nodes, 1).unwrap();
        let granted: Vec<&str> = advance.grant.iter().map(|s| s.node.as_str()).collect();
        assert_eq!(granted, ["node-1"]);
        rollouts.failed = Some(RolloutFailure {
            fingerprint: rollout_fingerprint(&v2),
            node: "node-1".into(),
            reason: "replacing web in place failed".into(),
            at_unix_ms: 2,
        });
        let after = progress(&[
            ("node-1", NodeShare::Empty),
            ("node-2", on_spec(&v1, true)),
            ("node-3", on_spec(&v1, true)),
        ]);
        let next = plan_advance(&app(), &v2, Some(&rollouts), &after, 3);
        assert!(
            next.as_ref().is_none_or(|advance| advance.grant.is_empty()),
            "{next:?}"
        );
        let plan = plan_release(
            &v2,
            Some(&rollouts),
            &shares(&[
                ("node-2", on_spec(&v1, true)),
                ("node-3", on_spec(&v1, true)),
            ]),
        );
        assert_eq!(desired_nodes(&plan), Vec::<String>::new());
    }

    #[test]
    fn a_never_released_app_is_gated_while_a_node_serves_another_version() {
        // #2951 review: v1 ran healthy on node-1 and node-2 but never on
        // node-3, so it was never released. Handing v2 to every node at
        // once would stop a stop-first app's serving replicas together, so
        // the nodes that run v1 hold on v2 (they keep v1) until the leader
        // grants them a step, within the budget.
        let v1 = budgeted("web:v1", 1, 0);
        let v2 = budgeted("web:v2", 1, 0);
        let entries = [
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, true)),
            ("node-3", on_spec(&v1, false)),
        ];
        let plan = plan_release(&v2, None, &shares(&entries));
        assert_eq!(desired_nodes(&plan), Vec::<String>::new());
        assert!(may_gate(&v2, None));
        let mut rollouts = AppRollouts::default();
        tick(&v2, &mut rollouts, &progress(&entries), 1);
        let active = rollouts.active.as_ref().expect("a rollout started");
        let in_flight: Vec<&str> = active.in_flight().map(|s| s.node.as_str()).collect();
        assert_eq!(in_flight, ["node-1"]);
    }

    #[test]
    fn a_released_app_with_a_drifted_healthy_node_stays_ungated() {
        // #2951 review: the gate for a version serving elsewhere is only for
        // apps that never released one. A released app in steady state isn't
        // gated by a node that runs another version healthy, so the planner
        // agrees with `may_gate`, which reads no reports for it.
        let rollouts = released(&["web:v1"]);
        let v1 = spec("web:v1");
        let entries = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v2", true)),
        ];
        assert!(!may_gate(&v1, Some(&rollouts)));
        assert!(rollout_gate(&v1, Some(&rollouts), shares(&entries).values()).is_none());
        let plan = plan_release(&v1, Some(&rollouts), &shares(&entries));
        assert_eq!(desired_nodes(&plan), ["node-1", "node-2"]);
        assert_eq!(
            plan_advance(&app(), &v1, Some(&rollouts), &progress(&entries), 1),
            None
        );
    }

    #[test]
    fn a_never_released_app_rolls_its_serving_node_then_the_never_ready_one() {
        // #2951 review: v1 serves on node-1 and never became healthy on
        // node-2. v2 is gated: node-1 rolls first, within the budget, while
        // node-2 holds; then node-2 gets its step and the rollout ends.
        let v1 = budgeted("web:v1", 1, 0);
        let v2 = budgeted("web:v2", 1, 0);
        let mut rollouts = AppRollouts::default();
        let start = [
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, false)),
        ];
        let granted = release_after_tick(&v2, &mut rollouts, &start, 1);
        assert_eq!(granted, ["node-1"]);
        let node_one_done = [
            ("node-1", on_spec(&v2, true)),
            ("node-2", on_spec(&v1, false)),
        ];
        let granted = release_after_tick(&v2, &mut rollouts, &node_one_done, 2);
        assert_eq!(granted, ["node-1", "node-2"]);
        let both_done = [
            ("node-1", on_spec(&v2, true)),
            ("node-2", on_spec(&v2, true)),
        ];
        tick(&v2, &mut rollouts, &progress(&both_done), 3);
        assert!(rollouts.active.is_none(), "{rollouts:?}");
    }

    #[test]
    fn a_first_deploy_and_a_fix_over_never_healthy_shares_stay_ungated() {
        // #2951: nothing serves that the new spec would replace, so every
        // node gets it at once, and no rollout starts.
        let v1 = budgeted("web:v1", 1, 0);
        let v2 = budgeted("web:v2", 1, 0);
        let first = [("node-1", NodeShare::Empty), ("node-2", NodeShare::Empty)];
        let fix = [
            ("node-1", on_spec(&v1, false)),
            ("node-2", NodeShare::Unsettled),
            ("node-3", NodeShare::Empty),
        ];
        for entries in [&first[..], &fix[..]] {
            let plan = plan_release(&v2, None, &shares(entries));
            assert_eq!(desired_nodes(&plan).len(), entries.len(), "{entries:?}");
            assert_eq!(
                plan_advance(&app(), &v2, None, &progress(entries), 1),
                None,
                "{entries:?}"
            );
        }
        // Once released, steady state reads no reports.
        let mut released = AppRollouts::default();
        released.release(&v2);
        assert!(!may_gate(&v2, Some(&released)));
    }

    #[test]
    fn a_step_over_a_share_that_is_all_down_spends_no_new_unavailability() {
        // #2951: node-1's replica never became healthy, so its node will
        // replace it in place, stop then start. The leader sees only that
        // the replica is down, and counts it so: the step adds nothing to
        // what's down, so it goes ahead even with no unavailable budget,
        // but alone. Its surge is still the app's (the leader can't tell a
        // replica that never became healthy from one that failed since),
        // so the step holds back node-2 and node-3 though node-1 won't use it.
        let v1 = budgeted("web:v1", 1, 0);
        let v2 = budgeted("web:v2", 1, 0);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let nodes = progress(&[
            ("node-1", NodeShare::Unsettled),
            ("node-2", on_spec(&v1, true)),
            ("node-3", on_spec(&v1, true)),
        ]);
        tick(&v2, &mut rollouts, &nodes, 1);
        let active = rollouts.active.as_ref().unwrap();
        let steps: Vec<(&str, u32, u32)> = active
            .in_flight()
            .map(|step| (step.node.as_str(), step.surge, step.unavailable))
            .collect();
        assert_eq!(steps, [("node-1", 1, 0)]);
    }

    #[test]
    fn steps_past_a_budget_failures_spent_go_one_at_a_time() {
        // Every node's health check fails at once (a loaded host, say):
        // failures alone have spent the budget. Each node's step adds
        // nothing to what's down, but only one may run at a time.
        let v1 = budgeted("web:v1", 0, 1);
        let v2 = budgeted("web:v2", 0, 1);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let nodes = progress(&[
            ("node-1", on_spec(&v1, false)),
            ("node-2", on_spec(&v1, false)),
            ("node-3", on_spec(&v1, false)),
        ]);
        let advance = tick(&v2, &mut rollouts, &nodes, 1).unwrap();
        assert_eq!(
            advance
                .grant
                .iter()
                .map(|step| step.node.as_str())
                .collect::<Vec<_>>(),
            ["node-1"]
        );
        assert_eq!(plan_advance(&app(), &v2, Some(&rollouts), &nodes, 2), None);
    }

    #[test]
    fn a_blue_green_node_needing_more_than_the_budget_runs_alone() {
        let v1: AppSpec = toml::from_str(
            "image = \"web:v1\"\nreplicas = 6\n[deploy]\nstrategy = \"blue-green\"\n",
        )
        .unwrap();
        let v2: AppSpec = toml::from_str(
            "image = \"web:v2\"\nreplicas = 6\n[deploy]\nstrategy = \"blue-green\"\n",
        )
        .unwrap();
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let mut nodes = progress(&[
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, true)),
        ]);
        for progress in nodes.values_mut() {
            progress.placed = 3;
            progress.healthy = 3;
        }
        tick(&v2, &mut rollouts, &nodes, 1);
        let active = rollouts.active.as_ref().unwrap();
        let steps: Vec<_> = active.in_flight().collect();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].surge, 3);
    }

    #[test]
    fn each_committed_advance_names_its_rollout_and_steps_as_events() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let v3 = spec("web:v3");
        let all_v1 = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        let before = rollouts.clone();
        tick(&v2, &mut rollouts, &progress(&all_v1), 1).unwrap();
        let events = rollout_events(&app(), &before, &rollouts);
        let messages: Vec<&str> = events.iter().map(|event| event.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "rollout 1 of default/web started: deploy to web:v2, max_surge 1, max_unavailable 0",
                "rollout 1 of default/web: node-1 may roll its share (surge 1, unavailable 0)",
            ]
        );
        assert_eq!(events[0].node, None);
        assert_eq!(events[1].node.as_deref(), Some("node-1"));
        assert_eq!(events[1].details["event"], "step-granted");
        assert_eq!(events[1].details["rollout"], "1");
        // A superseding rollout says which one it replaced; a finished
        // step and a completed rollout are events too.
        let before = rollouts.clone();
        let midway = [
            ("node-1", NodeShare::Unsettled),
            ("node-2", on("web:v1", true)),
        ];
        tick(&v3, &mut rollouts, &progress(&midway), 2).unwrap();
        let events = rollout_events(&app(), &before, &rollouts);
        assert!(
            events[0].message.ends_with("it supersedes rollout 1"),
            "{events:?}"
        );
        assert_eq!(events[0].details["supersedes"], "1");
        // node-1 finishes its v2 step and rolls to v3, then node-2 does.
        for (now, shares) in (3..).zip([
            [
                ("node-1", on("web:v2", true)),
                ("node-2", on("web:v1", true)),
            ],
            [
                ("node-1", on("web:v3", true)),
                ("node-2", on("web:v1", true)),
            ],
        ]) {
            tick(&v3, &mut rollouts, &progress(&shares), now);
        }
        let before = rollouts.clone();
        let done = [
            ("node-1", on("web:v3", true)),
            ("node-2", on("web:v3", true)),
        ];
        tick(&v3, &mut rollouts, &progress(&done), 5).unwrap();
        let messages: Vec<String> = rollout_events(&app(), &before, &rollouts)
            .into_iter()
            .map(|event| event.message)
            .collect();
        assert_eq!(
            messages,
            [
                "rollout 2 of default/web: node-2 finished its step",
                "rollout 2 of default/web completed on every node",
            ]
        );
    }

    /// #3076: the leader's write of an advance timed out, but the entry
    /// committed later. Its events come from the next record the leader
    /// reads, so they aren't lost; and a step granted and finished between
    /// two reads has both its events.
    #[test]
    fn events_come_from_the_committed_record_however_late_it_commits() {
        let mut rollouts = released(&["web:v1"]);
        let mut desired = DesiredState::default();
        desired.rollouts.insert(app(), rollouts.clone());
        let mut observer = RolloutObserver::default();
        // The first read is the baseline.
        assert!(observer.observe(&desired).is_empty());
        let v2 = spec("web:v2");
        let all_v1 = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        // Two advances commit before the leader reads again: the start and
        // node-1's step, then node-1's step finishing and node-2's grant.
        tick(&v2, &mut rollouts, &progress(&all_v1), 1).unwrap();
        let one_done = [
            ("node-1", on("web:v2", true)),
            ("node-2", on("web:v1", true)),
        ];
        tick(&v2, &mut rollouts, &progress(&one_done), 2).unwrap();
        desired.rollouts.insert(app(), rollouts.clone());
        let messages: Vec<String> = observer
            .observe(&desired)
            .into_iter()
            .map(|(_, event)| event.message)
            .collect();
        assert_eq!(
            messages,
            [
                "rollout 1 of default/web started: deploy to web:v2, max_surge 1, max_unavailable 0",
                "rollout 1 of default/web: node-1 finished its step",
                "rollout 1 of default/web: node-1 may roll its share (surge 1, unavailable 0)",
                "rollout 1 of default/web: node-2 may roll its share (surge 1, unavailable 0)",
            ]
        );
        // Read again, nothing new: no events twice.
        assert!(observer.observe(&desired).is_empty());
        // node-2 finishes and the rollout completes, in one advance.
        let done = [
            ("node-1", on("web:v2", true)),
            ("node-2", on("web:v2", true)),
        ];
        tick(&v2, &mut rollouts, &progress(&done), 3).unwrap();
        desired.rollouts.insert(app(), rollouts.clone());
        let messages: Vec<String> = observer
            .observe(&desired)
            .into_iter()
            .map(|(_, event)| event.message)
            .collect();
        assert_eq!(
            messages,
            [
                "rollout 1 of default/web: node-2 finished its step",
                "rollout 1 of default/web completed on every node",
            ]
        );
    }

    /// #3077: an ended rollout is kept as a summary, not with its steps.
    #[test]
    fn an_ended_rollout_is_kept_as_a_summary() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let mut state = vec![
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        for now in 1..8 {
            tick(&v2, &mut rollouts, &progress(&state), now);
            let plan = plan_release(&v2, Some(&rollouts), &shares(&state));
            for (name, share) in state.iter_mut() {
                if plan[&node(name)] == Release::Desired {
                    *share = on("web:v2", true);
                }
            }
        }
        assert_eq!(rollouts.active, None);
        let ended = &rollouts.history[0];
        assert_eq!(ended.outcome, RolloutOutcome::Completed);
        assert_eq!((ended.steps, ended.nodes), (2, 2));
        assert_eq!(ended.fingerprint, rollout_fingerprint(&v2));
        assert!(ended.finished_at_unix_ms >= ended.started_at_unix_ms);
    }

    #[test]
    fn the_council_refuses_an_advance_planned_from_an_older_record() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let nodes = progress(&[
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ]);
        let first = plan_advance(&app(), &v2, Some(&rollouts), &nodes, 1).unwrap();
        // A deposed leader planned the same advance: only one applies.
        let replay = first.clone();
        rollouts.advance(&first, &rollout_fingerprint(&v2)).unwrap();
        assert!(matches!(
            rollouts.advance(&replay, &rollout_fingerprint(&v2)),
            Err(crate::meat::deploy_types::RolloutAdvanceError::Stale { .. })
        ));
        // Nor does an advance for a spec that's no longer current apply.
        let mut fresh = released(&["web:v1"]);
        assert!(
            fresh
                .advance(&first, &rollout_fingerprint(&spec("web:v3")))
                .is_err()
        );
        assert_eq!(fresh.generation, 0);
    }

    /// The review of #1776, finding 1: v2 halts on node-1 (`auto_rollback =
    /// false`), so node-1 reports no converged version for good. A fix (v3)
    /// or a rollback (v1) must still reach every node: the carried step
    /// takes the newer version, and node-1 is handed it.
    #[test]
    fn a_halted_node_is_handed_the_fix_and_the_rollback() {
        for fix in ["web:v3", "web:v1"] {
            let mut rollouts = released(&["web:v1"]);
            let v2 = spec("web:v2");
            let fixed = spec(fix);
            let all_v1 = [
                ("node-1", on("web:v1", true)),
                ("node-2", on("web:v1", true)),
                ("node-3", on("web:v1", true)),
            ];
            tick(&v2, &mut rollouts, &progress(&all_v1), 1);
            rollouts.failed = Some(RolloutFailure {
                fingerprint: rollout_fingerprint(&v2),
                node: "node-1".into(),
                reason: "halted".into(),
                at_unix_ms: 2,
            });
            // Applying another spec clears the mark, as the state machine
            // does.
            rollouts.failed = None;
            let halted = [
                ("node-1", NodeShare::Unsettled),
                ("node-2", on("web:v1", true)),
                ("node-3", on("web:v1", true)),
            ];
            // Long past any grace, node-1 still reports nothing settled.
            for now in [3, 100_000, 200_000] {
                tick(&fixed, &mut rollouts, &progress(&halted), now);
                let plan = plan_release(&fixed, Some(&rollouts), &shares(&halted));
                assert_eq!(plan[&node("node-1")], Release::Desired, "{fix} at {now}");
            }
            // node-1 deploys the fix, then the others follow, one at a time.
            let mut state = halted.to_vec();
            state[0].1 = on(fix, true);
            for now in 300_000..300_006 {
                tick(&fixed, &mut rollouts, &progress(&state), now);
                let plan = plan_release(&fixed, Some(&rollouts), &shares(&state));
                for (name, share) in state.iter_mut() {
                    if plan[&node(name)] == Release::Desired {
                        *share = on(fix, true);
                    }
                }
            }
            assert_eq!(rollouts.active, None, "{fix}: {:#?}", rollouts.active);
            let last = rollouts.history.last().unwrap();
            assert_eq!(last.outcome, RolloutOutcome::Completed, "{fix}");
        }
    }

    /// The review of #1776, finding 2: lowering `max_surge` across a
    /// supersede carries more surge than the new budget. The council takes
    /// the start (it grants nothing), and nothing new is granted until the
    /// carried steps finish.
    #[test]
    fn a_supersede_that_lowers_the_budget_is_applied() {
        let v1 = budgeted("web:v1", 3, 0);
        let v2 = budgeted("web:v2", 3, 0);
        let v3 = budgeted("web:v3", 1, 0);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let names = ["node-1", "node-2", "node-3", "node-4"];
        let all_v1: Vec<(&str, NodeShare)> = names
            .iter()
            .map(|name| (*name, on_spec(&v1, true)))
            .collect();
        tick(&v2, &mut rollouts, &progress(&all_v1), 1);
        assert_eq!(rollouts.active.as_ref().unwrap().in_flight().count(), 3);
        let midway: Vec<(&str, NodeShare)> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let share = if i < 3 {
                    NodeShare::Unsettled
                } else {
                    on_spec(&v1, true)
                };
                (*name, share)
            })
            .collect();
        let advance = tick(&v3, &mut rollouts, &progress(&midway), 2).unwrap();
        assert!(advance.start.is_some());
        assert!(advance.grant.is_empty());
        // A grant of one more step on top of the carried three is refused.
        let mut extra = rollouts.clone();
        let over = RolloutAdvance {
            app_id: app(),
            generation: extra.generation,
            at_unix_ms: 3,
            start: None,
            finish: Vec::new(),
            grant: vec![NodeStep {
                node: "node-4".into(),
                fingerprint: rollout_fingerprint(&v3),
                surge: 1,
                unavailable: 0,
                granted_at_unix_ms: 3,
                finished_at_unix_ms: None,
            }],
            complete: false,
            relocate: Vec::new(),
            relocated: Vec::new(),
        };
        assert!(extra.advance(&over, &rollout_fingerprint(&v3)).is_err());
    }

    /// The review of #1776, finding 4: no rollout starts for a version that
    /// already completed because one node is briefly unhealthy before the
    /// release is recorded, nor for an app whose first version failed.
    #[test]
    fn no_rollout_starts_for_a_completed_version_or_a_failed_first_one() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let mut state = vec![
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        for now in 1..6 {
            tick(&v2, &mut rollouts, &progress(&state), now);
            let plan = plan_release(&v2, Some(&rollouts), &shares(&state));
            for (name, share) in state.iter_mut() {
                if plan[&node(name)] == Release::Desired {
                    *share = on("web:v2", true);
                }
            }
        }
        assert_eq!(rollouts.active, None);
        let wobbly = [
            ("node-1", on("web:v2", false)),
            ("node-2", on("web:v2", true)),
        ];
        assert_eq!(
            plan_advance(&app(), &v2, Some(&rollouts), &progress(&wobbly), 10),
            None
        );
        // A first version that failed: no release, nothing in flight.
        let failed = AppRollouts {
            failed: Some(RolloutFailure {
                fingerprint: rollout_fingerprint(&v2),
                node: "node-1".into(),
                reason: "broken".into(),
                at_unix_ms: 1,
            }),
            ..AppRollouts::default()
        };
        let mixed = [
            ("node-1", NodeShare::Unsettled),
            ("node-2", on("web:v2", true)),
        ];
        assert_eq!(
            plan_advance(&app(), &v2, Some(&failed), &progress(&mixed), 2),
            None
        );
    }

    /// Found by the model: a rollout that "completed" with no node placed,
    /// and a rollback to the released version after it, went to every node
    /// at once. A rollout needs a node to complete, and going back from a
    /// version that ended a rollout is gated.
    #[test]
    fn a_rollout_needs_a_node_to_complete_and_going_back_is_gated() {
        let mut rollouts = released(&["web:v1"]);
        let v1 = spec("web:v1");
        let v2 = spec("web:v2");
        tick(
            &v2,
            &mut rollouts,
            &progress(&[("node-1", on("web:v1", true))]),
            1,
        );
        // The app has no node for a while: the rollout stays in flight.
        let advance = tick(&v2, &mut rollouts, &BTreeMap::new(), 2).unwrap();
        assert!(!advance.complete);
        assert!(rollouts.active.is_some());
        // v2 completed but its release wasn't recorded; v1 applied again
        // is still a rollout.
        let mut ended = rollouts.clone();
        let done = ended.active.take().unwrap();
        ended
            .history
            .push(RolloutSummary::of(&done, RolloutOutcome::Completed, 3));
        assert!(rollout_gate(&v1, Some(&ended), []).is_some());
        // Once v1 completes again, steady state reads nothing.
        let mut back = ended.clone();
        let mut again = back.history.last().unwrap().clone();
        again.fingerprint = rollout_fingerprint(&v1);
        back.history.push(again);
        assert!(rollout_gate(&v1, Some(&back), []).is_none());
    }

    /// #3081: on a rollback, node-1's carried step is re-targeted at v1,
    /// and the leader still holds node-1's "v1, healthy" report from before
    /// it picked up its v2 step. The step must not end on that report: only
    /// once the leader has heard from node-1 twice since it saw the step.
    #[test]
    fn a_carried_step_waits_for_reports_sent_after_it_was_carried() {
        let mut rollouts = released(&["web:v1"]);
        let v1 = spec("web:v1");
        let v2 = spec("web:v2");
        let stale = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        tick(&v2, &mut rollouts, &progress(&stale), 1);
        let mut unheard = progress(&stale);
        for p in unheard.values_mut() {
            p.heard_since_carried = false;
        }
        // The rollback starts and carries node-1's step.
        let advance = tick(&v1, &mut rollouts, &unheard, 2).unwrap();
        assert!(advance.start.is_some());
        assert!(advance.finish.is_empty(), "{advance:#?}");
        // Not heard from since: the step stays, and node-2 waits.
        assert_eq!(
            plan_advance(&app(), &v1, Some(&rollouts), &unheard, 3),
            None
        );
        // Heard twice since, still on v1: the step ends, and it's over.
        let advance = tick(&v1, &mut rollouts, &progress(&stale), 4).unwrap();
        assert_eq!(advance.finish, ["node-1"]);
    }

    /// A rollout with node-1's step carried over from the one before, and
    /// the leader's note of its reports, for a 5 s report interval.
    struct Carried {
        active: ClusterRollout,
        note: CarriedReports,
        began: Instant,
    }

    impl Carried {
        /// The step is carried while the leader holds a report received and
        /// collected at 0 ms.
        fn start() -> Self {
            let mut rollouts = released(&["web:v1"]);
            let all = [
                ("node-1", on("web:v1", true)),
                ("node-2", on("web:v1", true)),
            ];
            tick(&spec("web:v2"), &mut rollouts, &progress(&all), 1);
            tick(&spec("web:v3"), &mut rollouts, &progress(&all), 2);
            let mut carried = Self {
                active: rollouts.active.clone().unwrap(),
                note: CarriedReports::for_report_interval(Duration::from_secs(5)),
                began: Instant::now(),
            };
            carried.hears(0, 0);
            assert!(!carried.confirmed());
            carried
        }

        /// The leader's tick sees a report received at `received` ms that
        /// its node collected at `collected` ms.
        fn hears(&mut self, received: u64, collected: i64) {
            // Far enough from the epoch for a clock set back.
            let clock = 1_000_000 + collected;
            let heard = Heard {
                received: self.began + Duration::from_millis(received),
                collected: SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(clock).unwrap()),
            };
            self.note
                .observe(&app(), Some(&self.active), |_| Some(heard));
        }

        fn confirmed(&self) -> bool {
            self.note.confirmed(&app(), self.active.id, "node-1")
        }
    }

    #[test]
    fn carried_reports_count_reports_after_the_step_was_first_seen() {
        let mut carried = Carried::start();
        // The same report again doesn't count; two newer ticks do.
        carried.hears(0, 0);
        carried.hears(5_000, 5_000);
        assert!(!carried.confirmed());
        carried.hears(5_000, 5_000);
        assert!(!carried.confirmed());
        carried.hears(9_990, 9_990);
        assert!(carried.confirmed());
        // Not for another rollout, nor once nothing is carried.
        let id = carried.active.id;
        assert!(!carried.note.confirmed(&app(), id + 1, "node-1"));
        carried.note.observe(&app(), None, |_| None);
        assert!(!carried.confirmed());
    }

    /// #3374: a node with news sends more than one report within a moment.
    /// Any number of them is one piece of evidence until a report interval
    /// has passed, whether or not the first was on its way when the step
    /// began.
    #[test]
    fn early_reports_close_together_do_not_confirm_a_carried_step() {
        let mut carried = Carried::start();
        // On its way when the step began: collected before, heard after.
        carried.hears(20, -30);
        for early in [500, 1_000, 2_000, 4_000] {
            carried.hears(early, i64::try_from(early).unwrap());
            assert!(!carried.confirmed(), "confirmed at {early} ms");
        }
        carried.hears(5_000, 5_000);
        assert!(carried.confirmed());
    }

    /// A report that took its time isn't a later one, and neither is an old
    /// state a busy node sends again.
    #[test]
    fn a_report_collected_early_does_not_confirm_a_carried_step_late() {
        let mut carried = Carried::start();
        carried.hears(100, 90);
        // Collected 200 ms after the first, held up for six seconds.
        carried.hears(6_500, 300);
        assert!(!carried.confirmed());
        // The node's loop is busy: the same state again.
        carried.hears(11_500, 300);
        assert!(!carried.confirmed());
        carried.hears(16_500, 16_500);
        assert!(carried.confirmed());
    }

    /// A node whose clock is set back an hour confirms its step all the
    /// same, two reports later.
    #[test]
    fn a_clock_set_back_only_delays_a_carried_step() {
        const HOUR: i64 = 3_600_000;
        let mut carried = Carried::start();
        carried.hears(5_000, 5_000 + HOUR);
        carried.hears(10_000, 10_000);
        assert!(!carried.confirmed());
        carried.hears(15_000, 15_000);
        assert!(carried.confirmed());
    }

    /// #3082 (R2-3): v2's rollout completed but its release record was
    /// lost, and a node then runs v1 again. A rollout starts to bring it
    /// back, rather than holding it on v1 for good.
    #[test]
    fn a_node_back_on_another_version_after_a_lost_release_gets_a_rollout() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let mut state = vec![
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        for now in 1..6 {
            tick(&v2, &mut rollouts, &progress(&state), now);
            let plan = plan_release(&v2, Some(&rollouts), &shares(&state));
            for (name, share) in state.iter_mut() {
                if plan[&node(name)] == Release::Desired {
                    *share = on("web:v2", true);
                }
            }
        }
        assert_eq!(rollouts.active, None);
        assert!(
            !is_rolled_out(&v2, Some(&rollouts)),
            "the release was never recorded"
        );
        let back = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v2", true)),
        ];
        let advance = tick(&v2, &mut rollouts, &progress(&back), 10).unwrap();
        assert!(advance.start.is_some());
        assert_eq!(advance.grant[0].node, "node-1");
    }

    #[test]
    fn steps_on_nodes_out_of_the_cluster_are_named() {
        let mut rollouts = released(&["web:v1"]);
        let all = [
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ];
        tick(&spec("web:v2"), &mut rollouts, &progress(&all), 1);
        let live: std::collections::HashSet<String> = ["node-2".to_string()].into();
        assert_eq!(
            steps_waiting_on_absent_nodes(Some(&rollouts), &live),
            [RolloutWait {
                node: "node-1".into(),
                rollout: 1,
                granted_at_unix_ms: 1,
                reason: Default::default(),
                os_rollout: None,
            }]
        );
        let everyone: std::collections::HashSet<String> =
            ["node-1".to_string(), "node-2".to_string()].into();
        assert!(steps_waiting_on_absent_nodes(Some(&rollouts), &everyone).is_empty());
        assert!(steps_waiting_on_absent_nodes(None, &live).is_empty());
    }

    mod model {
        //! A model cluster for the budget proptest (the review of #1776,
        //! finding 3): nodes that deploy what they're handed and take down
        //! what a deploy really takes down, halt or roll back, lose replicas,
        //! go quiet, leave and join; and an operator who supersedes, rolls
        //! back and changes the budget.
        use super::*;

        /// Whether the node publishes its pending state before it deploys,
        /// as `spawn_placement_reconciler` does since #3116 (pinned there by
        /// `a_node_rolling_a_new_version_stops_reporting_the_old_one_as_converged`).
        /// Set it to `false` and this proptest finds the escape #3116 closed.
        const PUBLISHES_PENDING_BEFORE_DEPLOY: bool = true;

        #[derive(Debug, Clone, Copy)]
        pub enum NodeEvent {
            Start,
            Advance,
            Fail { halt: bool },
            Lose(u32),
            Heal,
            Silent,
            Idle,
        }

        #[derive(Debug, Clone, Copy)]
        pub enum Operator {
            Nothing,
            Apply(usize),
            Rollback,
            Unplace(usize),
            Place(usize),
        }

        pub fn node_event() -> impl Strategy<Value = NodeEvent> {
            prop_oneof![
                4 => Just(NodeEvent::Start),
                4 => Just(NodeEvent::Advance),
                1 => any::<bool>().prop_map(|halt| NodeEvent::Fail { halt }),
                1 => (1u32..3).prop_map(NodeEvent::Lose),
                1 => Just(NodeEvent::Heal),
                1 => Just(NodeEvent::Silent),
                2 => Just(NodeEvent::Idle),
            ]
        }

        /// The model's time: rounds of a second, on both clocks.
        pub struct Clock {
            pub began: Instant,
            pub round: u64,
        }

        impl Clock {
            pub fn heard(&self, received: u64, collected: u64) -> Heard {
                Heard {
                    received: self.began + Duration::from_secs(received),
                    collected: SystemTime::UNIX_EPOCH + Duration::from_secs(collected),
                }
            }
        }

        pub fn operator() -> impl Strategy<Value = Operator> {
            prop_oneof![
                8 => Just(Operator::Nothing),
                2 => (0usize..4).prop_map(Operator::Apply),
                1 => Just(Operator::Rollback),
                1 => (0usize..10).prop_map(Operator::Unplace),
                1 => (0usize..10).prop_map(Operator::Place),
            ]
        }

        #[derive(Debug, Clone)]
        pub struct Node {
            pub name: NodeId,
            pub share: u32,
            pub placed: bool,
            pub runs: Option<AppSpec>,
            /// What it's deploying, and whether it's a first placement.
            pub deploying: Option<(AppSpec, bool)>,
            pub halted: bool,
            pub lost: u32,
            pub silent: bool,
            /// What the leader last heard from it: reports lag what the
            /// node does (#3081).
            pub view: Option<NodeProgress>,
            /// When the leader heard it, and when the node collected it.
            pub heard: Option<Heard>,
            /// The report on its way to the leader. The sender waits for
            /// the leader to take one before it collects the next.
            pub sending: Option<Report>,
            /// The placement answer on its way to the node: the spec it is
            /// handed, whether it's held, and the round it arrives. A node
            /// asks again only once it has acted on the last answer.
            pub handed: Option<Answer>,
        }

        #[derive(Debug, Clone)]
        pub struct Report {
            pub progress: Option<NodeProgress>,
            pub collected: u64,
            pub arrives: u64,
        }

        #[derive(Debug, Clone)]
        pub struct Answer {
            pub spec: AppSpec,
            pub held: bool,
            pub arrives: u64,
        }

        /// What one node does in a round, and how long its messages take.
        #[derive(Debug, Clone, Copy)]
        pub struct NodeRound {
            pub event: NodeEvent,
            /// It has news, so it reports without waiting for its timer.
            pub early: bool,
            /// Rounds a report collected now is on its way.
            pub transit: u64,
            /// Rounds a placement answer given now is on its way, or waits
            /// behind another app's turn.
            pub answer: u64,
        }

        impl NodeRound {
            /// Everything arrives at once, and the node reports.
            pub fn prompt(event: NodeEvent) -> Self {
                Self {
                    event,
                    early: true,
                    transit: 0,
                    answer: 0,
                }
            }
        }

        /// A round is a second, and a node's timer fires every five.
        pub const REPORT_INTERVAL: u64 = 5;

        pub fn node_round() -> impl Strategy<Value = NodeRound> {
            // Half the answers are prompt and half as slow as they get.
            let answer = prop_oneof![0u64..3, Just(5u64)];
            (node_event(), prop::bool::weighted(0.6), 0u64..3, answer).prop_map(
                |(event, early, transit, answer)| NodeRound {
                    event,
                    early,
                    transit,
                    answer,
                },
            )
        }

        impl Node {
            /// Report at once, past anything still on its way.
            pub fn report(&mut self, clock: &Clock) {
                self.sending = None;
                self.view = self.progress();
                self.heard = Some(clock.heard(clock.round, clock.round));
            }

            /// Collect a report that arrives `transit` rounds from now,
            /// unless the last one hasn't been taken yet.
            pub fn send_report(&mut self, round: u64, transit: u64) {
                if self.sending.is_none() {
                    self.sending = Some(Report {
                        progress: self.progress(),
                        collected: round,
                        arrives: round + transit,
                    });
                }
            }

            /// The leader takes the report on its way, if it's there.
            pub fn deliver(&mut self, clock: &Clock) {
                if let Some(report) = self.sending.take_if(|report| report.arrives <= clock.round) {
                    self.view = report.progress;
                    self.heard = Some(clock.heard(clock.round, report.collected));
                }
            }

            /// Whether the node's timer fires in `round`. Each node's fires
            /// in rounds of its own.
            pub fn timer_fires(&self, index: usize, round: u64) -> bool {
                (round + index as u64).is_multiple_of(REPORT_INTERVAL)
            }

            /// What the leader reads from this node's last report.
            pub fn leader_view(&self) -> Option<NodeProgress> {
                if !self.placed {
                    return None;
                }
                Some(self.view.clone().unwrap_or(NodeProgress {
                    placed: self.share,
                    share: NodeShare::Unsettled,
                    healthy: 0,
                    reported: false,
                    leaving: false,
                    heard_since_carried: false,
                }))
            }

            /// What the leader reads from this node's report.
            pub fn progress(&self) -> Option<NodeProgress> {
                if !self.placed {
                    return None;
                }
                let up = self.share.saturating_sub(self.lost);
                Some(if self.silent {
                    NodeProgress {
                        placed: self.share,
                        share: NodeShare::Unsettled,
                        healthy: 0,
                        reported: false,
                        leaving: false,
                        heard_since_carried: false,
                    }
                } else if let Some((spec, first)) = &self.deploying {
                    // A deploy takes down what its own table lets it.
                    let taken = if *first {
                        self.share
                    } else {
                        step_cost(spec, self.share).1
                    };
                    let healthy = up.saturating_sub(taken);
                    // The reconciler publishes the app's pending state
                    // before it deploys (#3116), so a node mid-deploy reports
                    // nothing converged. Without that, it went on naming the
                    // version it ran before.
                    let share = match &self.runs {
                        Some(runs) if !PUBLISHES_PENDING_BEFORE_DEPLOY => {
                            on_spec(runs, healthy == self.share)
                        }
                        _ => NodeShare::Unsettled,
                    };
                    NodeProgress {
                        placed: self.share,
                        share,
                        healthy,
                        reported: true,
                        leaving: false,
                        heard_since_carried: false,
                    }
                } else if self.halted {
                    NodeProgress {
                        placed: self.share,
                        share: NodeShare::Unsettled,
                        healthy: up,
                        reported: true,
                        leaving: false,
                        heard_since_carried: false,
                    }
                } else if let Some(spec) = &self.runs {
                    NodeProgress {
                        placed: self.share,
                        share: on_spec(spec, self.lost == 0),
                        healthy: up,
                        reported: true,
                        leaving: false,
                        heard_since_carried: false,
                    }
                } else {
                    NodeProgress {
                        placed: self.share,
                        share: NodeShare::Empty,
                        healthy: 0,
                        reported: true,
                        leaving: false,
                        heard_since_carried: false,
                    }
                })
            }
        }

        /// Check what the council holds against the budget: absolute
        /// bounds, the one exception being the steps a superseded rollout
        /// carried over (and one step alone).
        pub fn check_budget(rollouts: &AppRollouts) -> Result<(), TestCaseError> {
            let Some(active) = &rollouts.active else {
                return Ok(());
            };
            let in_flight: Vec<&NodeStep> = active.in_flight().collect();
            let carried = |step: &&&NodeStep| step.granted_at_unix_ms < active.started_at_unix_ms;
            let carried_surge: u32 = in_flight.iter().filter(carried).map(|s| s.surge).sum();
            let carried_down: u32 = in_flight
                .iter()
                .filter(carried)
                .map(|s| s.unavailable)
                .sum();
            let surge: u32 = in_flight.iter().map(|s| s.surge).sum();
            let down: u32 = in_flight.iter().map(|s| s.unavailable).sum();
            prop_assert!(
                in_flight.len() <= 1 || surge <= active.budget.max_surge.max(carried_surge),
                "surge {surge} over {:?} (carried {carried_surge}): {in_flight:#?}",
                active.budget
            );
            prop_assert!(
                in_flight.len() <= 1 || down <= active.budget.max_unavailable.max(carried_down),
                "unavailable {down} over {:?} (carried {carried_down}): {in_flight:#?}",
                active.budget
            );
            Ok(())
        }

        /// A start carries exactly the steps the superseded rollout had in
        /// flight, each re-targeted and spending at least what it did.
        pub fn check_carried(
            advance: &RolloutAdvance,
            superseded: Option<&ClusterRollout>,
        ) -> Result<(), TestCaseError> {
            let Some(start) = &advance.start else {
                return Ok(());
            };
            let before: Vec<&NodeStep> = superseded
                .map(|active| active.in_flight().collect())
                .unwrap_or_default();
            prop_assert_eq!(
                start
                    .steps
                    .iter()
                    .map(|step| step.node.as_str())
                    .collect::<Vec<_>>(),
                before
                    .iter()
                    .map(|step| step.node.as_str())
                    .collect::<Vec<_>>()
            );
            for (carried, old) in start.steps.iter().zip(&before) {
                prop_assert_eq!(&carried.fingerprint, &start.fingerprint);
                prop_assert_eq!(carried.granted_at_unix_ms, old.granted_at_unix_ms);
                prop_assert!(carried.surge >= old.surge && carried.unavailable >= old.unavailable);
            }
            Ok(())
        }

        /// The planner's "failures count" rule, from what it planned on: a
        /// grant never takes the unavailability (per node, the larger of its
        /// step's and what's already down) past `max_unavailable`, unless
        /// it's one step alone that adds nothing to what's down.
        pub fn check_unavailable(
            advance: &RolloutAdvance,
            rollouts: &AppRollouts,
            progress: &BTreeMap<NodeId, NodeProgress>,
        ) -> Result<(), TestCaseError> {
            let Some(active) = &rollouts.active else {
                return Ok(());
            };
            if advance.grant.is_empty() {
                return Ok(());
            }
            let granted = |node: &str| advance.grant.iter().any(|step| step.node == node);
            let down = |with_grants: bool| -> u32 {
                progress
                    .iter()
                    .map(|(node, p)| {
                        let step = active
                            .in_flight_on(&node.0)
                            .filter(|_| with_grants || !granted(&node.0))
                            .map_or(0, |step| step.unavailable);
                        step.max(p.missing())
                    })
                    .sum()
            };
            let (after, before) = (down(true), down(false));
            let others = active
                .in_flight()
                .filter(|step| !granted(&step.node))
                .count();
            prop_assert!(
                after <= active.budget.max_unavailable
                    || (advance.grant.len() == 1 && others == 0 && after == before),
                "a grant took unavailability to {after} (from {before}) over {:?}: {advance:#?}",
                active.budget
            );
            Ok(())
        }

        /// Every node deploying anything but a first placement does it
        /// inside a step in flight that pays for what the deploy spends.
        pub fn check_ledger(rollouts: &AppRollouts, nodes: &[Node]) -> Result<(), TestCaseError> {
            for node in nodes.iter().filter(|node| node.placed) {
                let Some((spec, false)) = &node.deploying else {
                    continue;
                };
                let step = rollouts
                    .active
                    .as_ref()
                    .and_then(|active| active.in_flight_on(&node.name.0));
                let Some(step) = step else {
                    return Err(TestCaseError::fail(format!(
                        "{} deploys {:?} with no step: {:#?}",
                        node.name.0, spec.image, rollouts.active
                    )));
                };
                let (surge, unavailable) = step_cost(spec, node.share);
                prop_assert!(
                    surge <= step.surge && unavailable <= step.unavailable,
                    "{} spends {surge}/{unavailable} on a {}/{} step",
                    node.name.0,
                    step.surge,
                    step.unavailable
                );
            }
            Ok(())
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// #1776 and its review: supersedes, rollbacks, budget changes,
        /// halted and failed nodes, quiet nodes, nodes leaving and joining.
        /// The council always applies the leader's advance; no node rolls
        /// outside a step that pays for it; the steps in flight stay within
        /// the budget (save what a superseded rollout carried, and one step
        /// alone); and once the operator applies a good version and the
        /// failures stop, every node ends on it and the rollout closes.
        ///
        /// Messages take time (#3374): a report is up to two rounds on its
        /// way and a placement answer up to five, and a node reports on its
        /// timer every five rounds and early in any round between. Two early
        /// reports can therefore overtake an answer; two timed ones can't.
        #[test]
        fn rollouts_stay_in_budget_and_finish_through_supersedes(
            shares in prop::collection::vec(1u32..4, 1..7),
            // `max_surge = 0` with `max_unavailable = 0` is refused at apply.
            budgets in prop::collection::vec(
                (0u32..4, 0u32..4).prop_map(|(s, u)| if s + u == 0 { (1, 0) } else { (s, u) }),
                4,
            ),
            rounds in prop::collection::vec(
                (
                    model::operator(),
                    prop::collection::vec(model::node_round(), 7),
                ),
                1..40,
            ),
            last_budget in 0usize..4,
        ) {
            use model::{Answer, Clock, Node, NodeEvent, NodeRound, Operator};
            let version = |n: usize, budget: usize| {
                let (s, u) = budgets[budget % budgets.len()];
                budgeted(&format!("web:v{n}"), s, u)
            };
            let v1 = version(1, 0);
            let mut rollouts = AppRollouts::default();
            rollouts.release(&v1);
            let mut desired = v1.clone();
            let mut next_version = 2;
            let mut nodes: Vec<Node> = shares
                .iter()
                .enumerate()
                .map(|(i, share)| Node {
                    name: node(&format!("node-{i}")),
                    share: *share,
                    placed: true,
                    runs: Some(v1.clone()),
                    deploying: None,
                    halted: false,
                    lost: 0,
                    silent: false,
                    view: None,
                    heard: None,
                    sending: None,
                    handed: None,
                })
                .collect();
            let mut clock = Clock { began: Instant::now(), round: 0 };
            for node in nodes.iter_mut() {
                node.report(&clock);
            }
            clock.round = 1;
            let mut carried = CarriedReports::for_report_interval(Duration::from_secs(
                model::REPORT_INTERVAL,
            ));

            // One round: the operator acts, the leader records a release
            // and advances the rollout, then every node acts on what it's
            // handed.
            let mut round = |operator: Operator,
                             events: &[NodeRound],
                             desired: &mut AppSpec,
                             rollouts: &mut AppRollouts,
                             nodes: &mut Vec<Node>,
                             carried: &mut CarriedReports,
                             clock: &Clock|
             -> Result<(), TestCaseError> {
                let count = nodes.len();
                let now = 1 + clock.round * 1_000;
                for node in nodes.iter_mut() {
                    node.deliver(clock);
                }
                match operator {
                    Operator::Nothing => {}
                    Operator::Apply(budget) => {
                        *desired = version(next_version, budget);
                        next_version += 1;
                        rollouts.failed = None;
                    }
                    Operator::Rollback => {
                        if let Some(last) = rollouts.last_released().cloned()
                            && rollout_fingerprint(&last) != rollout_fingerprint(desired)
                        {
                            *desired = last;
                            rollouts.failed = None;
                        }
                    }
                    Operator::Unplace(i) => {
                        let node = &mut nodes[i % count];
                        node.placed = false;
                        node.runs = None;
                        node.deploying = None;
                        node.halted = false;
                        node.handed = None;
                        node.report(clock);
                    }
                    Operator::Place(i) => {
                        let node = &mut nodes[i % count];
                        if !node.placed {
                            node.placed = true;
                            node.lost = 0;
                            node.report(clock);
                        }
                    }
                }
                let fingerprint = rollout_fingerprint(desired);
                // The leader plans from what nodes last reported, and from its
                // own note of the reports since it saw each carried step.
                let active = rollouts.active.clone();
                carried.observe(&app(), active.as_ref(), |name| {
                    let node = nodes.iter().find(|node| node.name.0 == name)?;
                    node.leader_view()
                        .is_some_and(|view| view.reported)
                        .then_some(node.heard)
                        .flatten()
                });
                let progress: BTreeMap<NodeId, NodeProgress> = nodes
                    .iter()
                    .filter_map(|node| {
                        let mut view = node.leader_view()?;
                        view.heard_since_carried = active.as_ref().is_some_and(|active| {
                            carried.confirmed(&app(), active.id, &node.name.0)
                        });
                        Some((node.name.clone(), view))
                    })
                    .collect();
                // The leader records a spec that runs healthy everywhere.
                let everywhere = !progress.is_empty()
                    && progress.values().all(|p| {
                        matches!(&p.share, NodeShare::Converged { fingerprint: f, healthy: true }
                            if *f == fingerprint)
                    });
                if everywhere && !is_rolled_out(desired, Some(rollouts)) {
                    rollouts.release(desired);
                    rollouts.failed = None;
                }
                if let Some(advance) = plan_advance(&app(), desired, Some(rollouts), &progress, now) {
                    let superseded = rollouts.active.clone();
                    rollouts
                        .advance(&advance, &fingerprint)
                        .map_err(|error| TestCaseError::fail(format!(
                            "the council refused the leader's advance: {error}: {advance:#?}"
                        )))?;
                    model::check_carried(&advance, superseded.as_ref())?;
                    model::check_unavailable(&advance, rollouts, &progress)?;
                }
                model::check_budget(rollouts)?;
                let shares: BTreeMap<NodeId, NodeShare> = progress
                    .iter()
                    .map(|(name, p)| (name.clone(), p.share.clone()))
                    .collect();
                // Owned copies: the plan borrows the record, which a node's
                // failure report changes below.
                let plan: BTreeMap<NodeId, Option<AppSpec>> =
                    plan_release(desired, Some(rollouts), &shares)
                        .into_iter()
                        .map(|(name, release)| {
                            let held = match release {
                                Release::Desired => None,
                                Release::Hold(previous) => Some(previous.clone()),
                                Release::FirstPlacement => Some(desired.clone()),
                            };
                            (name, held)
                        })
                        .collect();
                for (i, (node, does)) in nodes.iter_mut().zip(events).enumerate() {
                    if !node.placed {
                        continue;
                    }
                    // The leader answers from the plan of this round; the
                    // node acts on the answer when it arrives.
                    if node.handed.is_none() {
                        node.handed = plan.get(&node.name).map(|held| Answer {
                            spec: held.clone().unwrap_or_else(|| desired.clone()),
                            held: held.is_some(),
                            arrives: clock.round + does.answer,
                        });
                    }
                    let handed = node.handed.take_if(|answer| answer.arrives <= clock.round);
                    'act: {
                        match &does.event {
                            NodeEvent::Start => {
                                node.silent = false;
                                if node.deploying.is_some() {
                                    break 'act;
                                }
                                let first = node.runs.is_none() && !node.halted;
                                // A held node starts its spec only as a first
                                // placement.
                                let Some(Answer { spec: handed, .. }) =
                                    handed.filter(|answer| !answer.held || first)
                                else {
                                    break 'act;
                                };
                                let runs_it = node.runs.as_ref().is_some_and(|runs| {
                                    rollout_fingerprint(runs) == rollout_fingerprint(&handed)
                                });
                                if node.halted || !runs_it {
                                    node.deploying = Some((handed, first));
                                    node.halted = false;
                                }
                            }
                            NodeEvent::Advance => {
                                if let Some((spec, _)) = node.deploying.take() {
                                    node.runs = Some(spec);
                                }
                            }
                            NodeEvent::Fail { halt } => {
                                let Some((spec, false)) = node.deploying.take() else {
                                    break 'act;
                                };
                                node.halted = *halt;
                                let failed = rollout_fingerprint(&spec);
                                let released = rollouts
                                    .last_released()
                                    .map(rollout_fingerprint);
                                if failed == fingerprint
                                    && released.as_deref() != Some(failed.as_str())
                                    && rollouts.failed.is_none()
                                {
                                    rollouts.failed = Some(RolloutFailure {
                                        fingerprint: failed,
                                        node: node.name.0.clone(),
                                        reason: "model".into(),
                                        at_unix_ms: now,
                                    });
                                }
                            }
                            NodeEvent::Lose(n) => node.lost = (*n).min(node.share),
                            NodeEvent::Heal => node.lost = 0,
                            NodeEvent::Silent => {
                                node.silent = true;
                                node.report(clock);
                            }
                            NodeEvent::Idle => {}
                        }
                    }
                    if !node.silent && (node.timer_fires(i, clock.round) || does.early) {
                        node.send_report(clock.round, does.transit);
                    }
                }
                model::check_ledger(rollouts, nodes)
            };

            for (operator, events) in &rounds {
                round(*operator, events, &mut desired, &mut rollouts, &mut nodes, &mut carried,
                    &clock)?;
                clock.round += 1;
            }
            // Calm: every node is placed, heard and healthy, the operator
            // applies a good version, and nodes deploy what they're handed.
            for node in nodes.iter_mut() {
                node.placed = true;
                node.lost = 0;
                node.silent = false;
            }
            let count = nodes.len();
            let all = |event: NodeEvent| vec![NodeRound::prompt(event); count];
            round(Operator::Apply(last_budget), &all(NodeEvent::Idle), &mut desired,
                &mut rollouts, &mut nodes, &mut carried, &clock)?;
            // A carried step waits for two reports an interval apart.
            for _ in 0..(count * 10 + 10 + 2 * model::REPORT_INTERVAL as usize) {
                for events in [all(NodeEvent::Start), all(NodeEvent::Advance)] {
                    clock.round += 1;
                    round(Operator::Nothing, &events, &mut desired, &mut rollouts, &mut nodes,
                        &mut carried, &clock)?;
                }
            }
            for node in &nodes {
                prop_assert!(
                    node.runs.as_ref().map(rollout_fingerprint)
                        == Some(rollout_fingerprint(&desired))
                        && node.deploying.is_none()
                        && !node.halted,
                    "{node:?} never reached {:?}: {:#?}",
                    desired.image,
                    rollouts.active
                );
            }
            prop_assert_eq!(rollouts.active.as_ref(), None);
        }
    }

    #[test]
    fn a_spec_is_rolled_out_once_it_is_the_newest_released_one() {
        // A new app with no rollout recorded yet is still rolling out.
        assert!(!is_rolled_out(&spec("web:v1"), None));
        assert!(!is_rolled_out(
            &spec("web:v1"),
            Some(&AppRollouts::default())
        ));
        // Released: rolled out.
        let rollouts = released(&["web:v1"]);
        assert!(is_rolled_out(&spec("web:v1"), Some(&rollouts)));
        // A changed spec isn't, until it's released in its turn.
        assert!(!is_rolled_out(&spec("web:v2"), Some(&rollouts)));
        // An older release that isn't the newest doesn't count: v1 again
        // after v2 rolls out has to roll out again.
        let rollouts = released(&["web:v1", "web:v2"]);
        assert!(!is_rolled_out(&spec("web:v1"), Some(&rollouts)));
        // A scale change keeps the version, so it never waits.
        let mut scaled = spec("web:v2");
        scaled.replicas = crate::config::Replicas::Fixed(7);
        assert!(is_rolled_out(&scaled, Some(&rollouts)));
    }

    fn drain_step(ordinal: u32, from: &str, unavailable: u32) -> ReplicaStep {
        ReplicaStep {
            ordinal,
            from: from.to_string(),
            holder: StepHolder::Drain,
            unavailable,
            surge: 1,
            granted_at_unix_ms: 1,
        }
    }

    /// #3098: a drain's step spends the same `max_unavailable` as the
    /// rollout's own. While a drain holds the whole budget, no node may take
    /// a replica down; once the step is released, the rollout carries on.
    #[test]
    fn a_drains_step_spends_the_rollouts_unavailable_budget() {
        let v1 = budgeted("web:v1", 0, 1);
        let v2 = budgeted("web:v2", 0, 1);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        rollouts.relocating.push(drain_step(3, "node-9", 1));
        let nodes = progress(&[
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, true)),
        ]);
        let started = tick(&v2, &mut rollouts, &nodes, 2).unwrap();
        assert!(started.start.is_some());
        assert!(started.grant.is_empty(), "{:?}", started.grant);
        assert_eq!(plan_advance(&app(), &v2, Some(&rollouts), &nodes, 3), None);
        assert_eq!(rollouts.unavailable_in_flight(), 1);

        // A move's step counts the same; one that spends nothing doesn't.
        rollouts.relocating[0].holder = StepHolder::Move { id: 1 };
        assert_eq!(plan_advance(&app(), &v2, Some(&rollouts), &nodes, 3), None);
        rollouts.relocating[0].unavailable = 0;
        let advance = tick(&v2, &mut rollouts, &nodes, 4).unwrap();
        assert_eq!(advance.grant.len(), 1);
        assert_eq!(advance.grant[0].node, "node-1");
        assert_eq!(rollouts.relocating.len(), 1, "the rollout leaves it alone");
    }

    /// A node a drain is moving the app off gets no step: its replica
    /// reaches the new version by moving. The rollout can't complete until
    /// it has moved (the node is then no longer placed) or the drain ends.
    #[test]
    fn a_node_a_drain_is_emptying_gets_no_step() {
        let mut rollouts = released(&["web:v1"]);
        let v2 = spec("web:v2");
        let mut nodes = progress(&[
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v1", true)),
        ]);
        nodes.get_mut(&node("node-1")).unwrap().leaving = true;
        let advance = tick(&v2, &mut rollouts, &nodes, 1).unwrap();
        assert_eq!(advance.grant.len(), 1);
        assert_eq!(advance.grant[0].node, "node-2");

        // node-2 is done and node-1 still holds the old version: nothing
        // to grant, and not complete.
        let mut waiting = progress(&[
            ("node-1", on("web:v1", true)),
            ("node-2", on("web:v2", true)),
        ]);
        waiting.get_mut(&node("node-1")).unwrap().leaving = true;
        let advance = tick(&v2, &mut rollouts, &waiting, 2).unwrap();
        assert_eq!(advance.finish, ["node-2"]);
        assert!(!advance.complete);
        assert_eq!(
            plan_advance(&app(), &v2, Some(&rollouts), &waiting, 3),
            None
        );

        // Its replica moved to node-3, which started the new version as a
        // first placement: the rollout completes.
        let moved = progress(&[
            ("node-2", on("web:v2", true)),
            ("node-3", on("web:v2", true)),
        ]);
        assert!(tick(&v2, &mut rollouts, &moved, 4).unwrap().complete);
    }

    /// A known edge (#3098): a drain's replacement starts the current
    /// version on its new node as a first placement, outside any step.
    /// While it starts it counts as a replica down on that node, so the
    /// rollout takes no other replica down past the budget. The only step
    /// that may go is the replacement's own, which adds nothing.
    #[test]
    fn a_drains_replacement_still_starting_counts_as_a_replica_down() {
        let v1 = budgeted("web:v1", 0, 1);
        let v2 = budgeted("web:v2", 0, 1);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        let mut nodes = progress(&[
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, true)),
            ("node-4", NodeShare::Unsettled),
        ]);
        let advance = tick(&v2, &mut rollouts, &nodes, 1).unwrap();
        let granted: Vec<&str> = advance.grant.iter().map(|s| s.node.as_str()).collect();
        assert_eq!(granted, ["node-4"]);
        assert_eq!(plan_advance(&app(), &v2, Some(&rollouts), &nodes, 2), None);

        // It serves: its step finishes, and the next node rolls.
        nodes.insert(
            node("node-4"),
            progress(&[("node-4", on_spec(&v2, true))])
                .remove(&node("node-4"))
                .unwrap(),
        );
        let advance = tick(&v2, &mut rollouts, &nodes, 3).unwrap();
        assert_eq!(advance.finish, ["node-4"]);
        let granted: Vec<&str> = advance.grant.iter().map(|s| s.node.as_str()).collect();
        assert_eq!(granted, ["node-1"]);
    }

    #[test]
    fn what_the_rollout_spends_after_an_advance_counts_its_grants_and_finishes() {
        let v1 = budgeted("web:v1", 0, 2);
        let v2 = budgeted("web:v2", 0, 2);
        let mut rollouts = AppRollouts::default();
        rollouts.release(&v1);
        assert_eq!(roll_unavailable_after(Some(&rollouts), None), 0);
        let all_v1 = [
            ("node-1", on_spec(&v1, true)),
            ("node-2", on_spec(&v1, true)),
            ("node-3", on_spec(&v1, true)),
        ];
        let first = plan_advance(&app(), &v2, Some(&rollouts), &progress(&all_v1), 1).unwrap();
        assert_eq!(first.grant.len(), 2);
        assert_eq!(roll_unavailable_after(Some(&rollouts), Some(&first)), 2);
        rollouts.advance(&first, &rollout_fingerprint(&v2)).unwrap();
        assert_eq!(roll_unavailable_after(Some(&rollouts), None), 2);

        // node-1 finishes and node-3 is granted in one advance.
        let midway = [
            ("node-1", on_spec(&v2, true)),
            ("node-2", on_spec(&v1, true)),
            ("node-3", on_spec(&v1, true)),
        ];
        let second = plan_advance(&app(), &v2, Some(&rollouts), &progress(&midway), 2).unwrap();
        assert_eq!(second.finish, ["node-1"]);
        assert_eq!(second.grant.len(), 1);
        assert_eq!(roll_unavailable_after(Some(&rollouts), Some(&second)), 2);
    }

    /// The model behind `a_drain_and_a_rollout_spend_one_budget`: one
    /// replica to a node, each either starting, serving, rolling to a new
    /// version or lost; some nodes draining.
    mod shared {
        use super::*;
        use crate::cluster::drain::{self, Leaving, ReplicaView, StepInputs};
        use std::collections::BTreeSet;

        #[derive(Debug, Clone, Copy)]
        pub enum Operator {
            Nothing,
            Apply,
            Drain(usize),
            Undrain(usize),
        }

        #[derive(Debug, Clone, Copy)]
        pub enum NodeEvent {
            Start,
            Advance,
            Lose,
            Heal,
            Idle,
        }

        pub fn operator() -> impl Strategy<Value = Operator> {
            prop_oneof![
                6 => Just(Operator::Nothing),
                2 => Just(Operator::Apply),
                3 => (0usize..8).prop_map(Operator::Drain),
                1 => (0usize..8).prop_map(Operator::Undrain),
            ]
        }

        pub fn node_event() -> impl Strategy<Value = NodeEvent> {
            prop_oneof![
                4 => Just(NodeEvent::Start),
                4 => Just(NodeEvent::Advance),
                1 => Just(NodeEvent::Lose),
                1 => Just(NodeEvent::Heal),
                2 => Just(NodeEvent::Idle),
            ]
        }

        #[derive(Debug, Clone)]
        pub struct Replica {
            pub ordinal: u32,
            /// Index of the version it runs, or is starting.
            pub version: usize,
            /// A first placement that hasn't come up yet.
            pub starting: bool,
            /// The version it's rolling to, and whether the roll took it
            /// down (a stop-first step).
            pub rolling: Option<(usize, bool)>,
            pub lost: bool,
        }

        impl Replica {
            pub fn serving(&self) -> bool {
                !self.lost && !self.starting && !matches!(self.rolling, Some((_, true)))
            }
        }

        pub struct Cluster {
            pub want: usize,
            pub max_unavailable: u32,
            pub versions: Vec<AppSpec>,
            pub desired: usize,
            pub nodes: Vec<Option<Replica>>,
            pub draining: Vec<bool>,
            pub rollouts: AppRollouts,
            pub next_ordinal: u32,
        }

        pub fn name(index: usize) -> String {
            format!("node-{index}")
        }

        impl Cluster {
            pub fn serving(&self) -> usize {
                self.nodes
                    .iter()
                    .flatten()
                    .filter(|replica| replica.serving())
                    .count()
            }

            fn spec(&self) -> &AppSpec {
                &self.versions[self.desired]
            }

            fn views(&self) -> Vec<ReplicaView> {
                self.nodes
                    .iter()
                    .enumerate()
                    .filter_map(|(index, replica)| {
                        let replica = replica.as_ref()?;
                        Some(ReplicaView {
                            ordinal: replica.ordinal,
                            node: name(index),
                            serving: Some(replica.serving()),
                        })
                    })
                    .collect()
            }

            fn draining(&self) -> BTreeSet<String> {
                (0..self.nodes.len())
                    .filter(|index| self.draining[*index])
                    .map(name)
                    .collect()
            }

            fn progress(&self) -> BTreeMap<NodeId, NodeProgress> {
                // A draining node is passed over only while its replica is
                // really moving, as `app_progress` reads it.
                let emptying = drain::emptying(
                    self.want,
                    Some(&self.rollouts),
                    &self.views(),
                    &self.draining(),
                );
                let mut progress = BTreeMap::new();
                for (index, replica) in self.nodes.iter().enumerate() {
                    let Some(replica) = replica else { continue };
                    let share = if replica.starting || replica.rolling.is_some() {
                        NodeShare::Unsettled
                    } else {
                        on_spec(&self.versions[replica.version], replica.serving())
                    };
                    progress.insert(
                        node(&name(index)),
                        NodeProgress {
                            placed: 1,
                            share,
                            healthy: u32::from(replica.serving()),
                            reported: true,
                            leaving: emptying.contains(&name(index)),
                            heard_since_carried: true,
                        },
                    );
                }
                progress
            }

            /// The leader's tick up to its Raft write: record a release,
            /// plan the rollout, plan the drain's steps against what the
            /// rollout spends, and commit both as one advance.
            pub fn advance(&mut self, now: u64) -> Result<(), TestCaseError> {
                let spec = self.spec().clone();
                let fingerprint = rollout_fingerprint(&spec);
                let progress = self.progress();
                let everywhere = !progress.is_empty()
                    && progress.values().all(|p| {
                        matches!(&p.share, NodeShare::Converged { fingerprint: f, healthy: true }
                            if *f == fingerprint)
                    });
                if everywhere && !is_rolled_out(&spec, Some(&self.rollouts)) {
                    self.rollouts.release(&spec);
                }
                let roll = plan_advance(&app(), &spec, Some(&self.rollouts), &progress, now);
                let replicas = self.views();
                let draining = self.draining();
                let steps = drain::plan_app_steps(&StepInputs {
                    want: self.want,
                    max_unavailable: self.max_unavailable,
                    moves: true,
                    roll_unavailable: roll_unavailable_after(Some(&self.rollouts), roll.as_ref()),
                    rollouts: Some(&self.rollouts),
                    replicas: &replicas,
                    draining: &draining,
                    now_unix_ms: now,
                });
                let mut advance = roll
                    .unwrap_or_else(|| RolloutAdvance::new(app(), self.rollouts.generation, now));
                advance.relocate = steps.relocate;
                advance.relocated = steps.relocated;
                if !advance.is_empty() {
                    self.rollouts
                        .advance(&advance, &fingerprint)
                        .map_err(|error| {
                            TestCaseError::fail(format!(
                                "the council refused the leader's advance: {error}: {advance:#?}"
                            ))
                        })?;
                }
                Ok(())
            }

            /// The scheduling pass, as far as a drain goes: place a
            /// replacement on a free node for each replica the app is
            /// short of off the draining nodes, stop the leaving replicas
            /// `drain::stoppable` lets go, and trim what's over the count,
            /// keeping the serving replicas first.
            pub fn pass(&mut self) {
                let staying = |cluster: &Cluster| -> Vec<usize> {
                    (0..cluster.nodes.len())
                        .filter(|i| cluster.nodes[*i].is_some() && !cluster.draining[*i])
                        .collect()
                };
                let mut kept = staying(self);
                kept.sort_by_key(|i| {
                    let replica = self.nodes[*i].as_ref().unwrap();
                    (!replica.serving(), replica.ordinal)
                });
                for index in kept.into_iter().skip(self.want) {
                    self.nodes[index] = None;
                }
                let short = self.want.saturating_sub(staying(self).len());
                let free: Vec<usize> = (0..self.nodes.len())
                    .filter(|i| self.nodes[*i].is_none() && !self.draining[*i])
                    .take(short)
                    .collect();
                for index in free {
                    self.nodes[index] = Some(Replica {
                        ordinal: self.next_ordinal,
                        version: self.desired,
                        starting: true,
                        rolling: None,
                        lost: false,
                    });
                    self.next_ordinal += 1;
                }
                let staying = staying(self);
                let serving_staying = staying
                    .iter()
                    .filter(|i| self.nodes[**i].as_ref().unwrap().serving())
                    .count();
                let names: Vec<String> = (0..self.nodes.len()).map(name).collect();
                let leaving: Vec<(Leaving, &str)> = (0..self.nodes.len())
                    .filter(|i| self.draining[*i])
                    .filter_map(|i| {
                        let replica = self.nodes[i].as_ref()?;
                        Some((
                            Leaving {
                                ordinal: replica.ordinal,
                                serving: replica.serving(),
                            },
                            names[i].as_str(),
                        ))
                    })
                    .collect();
                let stops = drain::stoppable(
                    &leaving,
                    Some(&self.rollouts),
                    serving_staying,
                    self.want,
                    self.max_unavailable,
                    self.want.saturating_sub(staying.len()),
                );
                for slot in self.nodes.iter_mut() {
                    if slot
                        .as_ref()
                        .is_some_and(|replica| stops.contains(&replica.ordinal))
                    {
                        *slot = None;
                    }
                }
            }

            /// Every node acts on what the leader hands it.
            pub fn act(&mut self, events: &[NodeEvent], failures: bool) {
                let spec = self.spec().clone();
                let shares: BTreeMap<NodeId, NodeShare> = self
                    .progress()
                    .into_iter()
                    .map(|(name, progress)| (name, progress.share))
                    .collect();
                let handed: BTreeSet<NodeId> = plan_release(&spec, Some(&self.rollouts), &shares)
                    .into_iter()
                    .filter(|(_, release)| *release == Release::Desired)
                    .map(|(name, _)| name)
                    .collect();
                let takes_down = step_cost(&spec, 1).1 > 0;
                for (index, event) in events.iter().enumerate().take(self.nodes.len()) {
                    let Some(replica) = self.nodes[index].as_mut() else {
                        continue;
                    };
                    match event {
                        NodeEvent::Start => {
                            if !replica.starting
                                && replica.rolling.is_none()
                                && replica.version != self.desired
                                && handed.contains(&node(&name(index)))
                            {
                                replica.rolling = Some((self.desired, takes_down));
                            }
                        }
                        NodeEvent::Advance => {
                            if replica.starting {
                                replica.starting = false;
                            } else if let Some((version, _)) = replica.rolling.take() {
                                replica.version = version;
                            }
                        }
                        NodeEvent::Lose if failures => replica.lost = true,
                        NodeEvent::Heal => replica.lost = false,
                        NodeEvent::Lose | NodeEvent::Idle => {}
                    }
                }
            }

            /// The ledger against the budget: the drain's steps alone never
            /// spend more than `max_unavailable`, and nor do they with the
            /// rollout's, the one exception being a rollout step that runs
            /// alone on a node already down by what it spends.
            pub fn check_ledger(&self) -> Result<(), TestCaseError> {
                let relocating: u32 = self.rollouts.relocating.iter().map(|s| s.unavailable).sum();
                let rolling = self
                    .rollouts
                    .active
                    .iter()
                    .flat_map(|active| active.in_flight())
                    .count();
                prop_assert!(
                    relocating <= self.max_unavailable,
                    "replica steps spend {relocating} of {}: {:#?}",
                    self.max_unavailable,
                    self.rollouts.relocating
                );
                prop_assert!(
                    rolling <= 1 || self.rollouts.unavailable_in_flight() <= self.max_unavailable,
                    "steps spend {} of {}: {:#?}",
                    self.rollouts.unavailable_in_flight(),
                    self.max_unavailable,
                    self.rollouts
                );
                Ok(())
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// #3098: a drain and a rolling deploy spend one budget. A model
        /// cluster runs rollouts (superseded now and then) while nodes are
        /// drained and uncordoned, replicas start, roll, fail and heal,
        /// and some scheduling passes are skipped. Every round the council
        /// applies the leader's one advance, and the steps in flight stay
        /// within `max_unavailable` (save one rollout step alone). With no
        /// failures, the app never has fewer serving replicas than its
        /// count less `max_unavailable`. Once things calm down, every
        /// draining node with somewhere to send its replica is empty; and
        /// once the drains end, the rollout closes on the newest version
        /// and no step is left.
        #[test]
        fn a_drain_and_a_rollout_spend_one_budget(
            node_count in 2usize..7,
            want in 1usize..5,
            budget in (0u32..3, 0u32..3).prop_map(|(s, u)| if s + u == 0 { (1, 0) } else { (s, u) }),
            failures in any::<bool>(),
            rounds in prop::collection::vec(
                (shared::operator(), prop::bool::weighted(0.8), prop::collection::vec(shared::node_event(), 7)),
                1..40,
            ),
        ) {
            use shared::{Cluster, NodeEvent, Operator, Replica};
            let want = want.min(node_count);
            let (max_surge, max_unavailable) = budget;
            let versions: Vec<AppSpec> = (1..=4)
                .map(|n| toml::from_str(&format!(
                    "image = \"web:v{n}\"\nreplicas = {want}\n[deploy]\nmax_surge = {max_surge}\n\
                     max_unavailable = {max_unavailable}\n"
                )).unwrap())
                .collect();
            let mut rollouts = AppRollouts::default();
            rollouts.release(&versions[0]);
            let mut cluster = Cluster {
                want,
                max_unavailable,
                versions,
                desired: 0,
                nodes: (0..node_count)
                    .map(|index| (index < want).then_some(Replica {
                        ordinal: index as u32,
                        version: 0,
                        starting: false,
                        rolling: None,
                        lost: false,
                    }))
                    .collect(),
                draining: vec![false; node_count],
                rollouts,
                next_ordinal: want as u32,
            };
            let floor = want.saturating_sub(max_unavailable as usize);
            let mut now = 1u64;
            // The floor is only promised while nothing fails: a replica
            // that failed may be stopped and replaced, and the app is short
            // of it until its replacement serves.
            let mut round = |cluster: &mut Cluster, operator: Operator, pass: bool, events: &[NodeEvent], lose: bool|
             -> Result<(), TestCaseError> {
                now += 1_000;
                match operator {
                    Operator::Nothing => {}
                    Operator::Apply => {
                        cluster.desired = (cluster.desired + 1).min(cluster.versions.len() - 1);
                    }
                    Operator::Drain(index) => cluster.draining[index % node_count] = true,
                    Operator::Undrain(index) => {
                        cluster.draining[index % node_count] = false;
                        // The state machine's `Uncordon`, which ends the drain.
                        let draining = cluster.draining.clone();
                        cluster.rollouts.drop_ended_drains(|node| {
                            (0..node_count).any(|i| draining[i] && shared::name(i) == node)
                        });
                    }
                }
                cluster.advance(now)?;
                cluster.check_ledger()?;
                if pass {
                    cluster.pass();
                }
                cluster.act(events, lose);
                if !failures {
                    prop_assert!(
                        cluster.serving() >= floor,
                        "{} serving, below {floor}: {:#?} {:#?}",
                        cluster.serving(),
                        cluster.nodes,
                        cluster.rollouts
                    );
                }
                Ok(())
            };
            for (operator, pass, events) in &rounds {
                round(&mut cluster, *operator, *pass, events, failures)?;
            }

            // Calm: nothing fails, every pass runs, nodes do what they're
            // handed.
            let start = vec![NodeEvent::Start; node_count];
            let advance = vec![NodeEvent::Advance; node_count];
            let heal = vec![NodeEvent::Heal; node_count];
            round(&mut cluster, Operator::Nothing, true, &heal, false)?;
            for _ in 0..(node_count * 8 + 8) {
                for events in [&start, &advance] {
                    round(&mut cluster, Operator::Nothing, true, events, false)?;
                }
            }
            let staying = (0..node_count)
                .filter(|i| cluster.nodes[*i].is_some() && !cluster.draining[*i])
                .count();
            let free = (0..node_count)
                .filter(|i| cluster.nodes[*i].is_none() && !cluster.draining[*i])
                .count();
            let leaving = (0..node_count)
                .filter(|i| cluster.nodes[*i].is_some() && cluster.draining[*i])
                .count();
            prop_assert!(
                leaving == 0 || (staying < want && free == 0),
                "{leaving} replicas still on draining nodes with {staying} of {want} \
                 elsewhere and {free} free nodes: {:#?} {:#?}",
                cluster.nodes,
                cluster.rollouts
            );
            // A replica stuck on a draining node rolled where it is, so the
            // rollout closed without waiting for the drains to end (the
            // review of #3124).
            for replica in cluster.nodes.iter().flatten() {
                prop_assert!(
                    replica.serving() && replica.version == cluster.desired,
                    "{replica:?} never reached version {} with the drains still on: {:#?} {:#?}",
                    cluster.desired,
                    cluster.nodes,
                    cluster.rollouts
                );
            }
            prop_assert_eq!(cluster.rollouts.active.as_ref(), None);

            // Every drain ends: the rollout closes and no step is left.
            for index in 0..node_count {
                round(&mut cluster, Operator::Undrain(index), true, &start, false)?;
            }
            for _ in 0..(node_count * 8 + 8) {
                for events in [&start, &advance] {
                    round(&mut cluster, Operator::Nothing, true, events, false)?;
                }
            }
            let replicas: Vec<&Replica> = cluster.nodes.iter().flatten().collect();
            prop_assert_eq!(replicas.len(), want);
            for replica in replicas {
                prop_assert!(
                    replica.serving() && replica.version == cluster.desired && replica.rolling.is_none(),
                    "{replica:?} never reached version {}: {:#?}",
                    cluster.desired,
                    cluster.rollouts
                );
            }
            prop_assert_eq!(cluster.rollouts.active.as_ref(), None);
            prop_assert_eq!(&cluster.rollouts.relocating, &Vec::new());
        }
    }
}
