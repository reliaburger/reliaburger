//! Draining a node (#656): cordon it, move what can move, name the rest.
//!
//! `relish drain <node>` writes a [`DrainRecord`] through
//! `RaftRequest::DrainStart`. In the same entry the state machine sets the
//! node's [`CordonReason::Drain`](crate::cluster::cordon::CordonReason)
//! mark, so the node takes no new work, and that reason moves work. From
//! then on the leader's scheduling pass does the moving, one rule per kind
//! of workload ([`AppDrain`]):
//!
//! - A replica of an app that can restart elsewhere **moves**. The pass
//!   places its replacement on another node first and keeps the old one
//!   running until the app has enough serving replicas without it
//!   ([`releasable`]), so a drain never takes an app below its availability
//!   budget: its replica count less the deploy's `max_unavailable`. One
//!   that no other node can take **waits** where it is, with the
//!   scheduler's reason ([`WaitingWorkload`], #3218). `--force`, run once
//!   it waits, stops it too ([`Blocker::NoNode`], #3227), and its app runs
//!   that many replicas short until the drain ends.
//! - A replica whose data lives on the node (a managed volume or a host
//!   path) **blocks** the drain, named with its [`Blocker`]. The drain never
//!   stops it by itself, however long it waits. `--force` stops it, leaves
//!   its data where it is, and records it as a [`ForcedStop`], never as a
//!   move.
//! - A daemon set's copy **stays**: it runs on every node by design.
//! - Job work isn't moved. Job grants already skip a cordoned node. Chunks
//!   of a run that replays at least once (a bulk task array, or a job with
//!   `replay_unknown`) go back to the queue; the task-array leader requeues
//!   them. Chunks of a single-attempt run are waited for, named, until they
//!   finish.
//!
//! The stops spend the app's one availability budget, the same one its
//! rolling deploys spend (#3098). The leader commits a
//! [`ReplicaStep`] for each replica a drain may stop ([`plan_steps`], in
//! the same Raft entry as the rollout's own steps), and the scheduling pass
//! stops only a replica that holds one ([`stoppable`]). The rollout
//! planner counts those steps before it lets a node take replicas down,
//! and the drain counts the rollout's, so the two never each spend the
//! budget. A new leader reads the steps from the council and grants none
//! twice.
//!
//! [`status`] reads all of it from the council's desired state, and checks
//! it against what the drained node itself last said it runs
//! ([`NodeActivity`]): a replica the drain moved off stops with its grace
//! and its `pre_stop` hook, so the node isn't drained until its own fresh
//! report shows it gone. A requeued chunk is the same: the council's state
//! takes it from the node at once, but the node only hears at the leader's
//! next task sync, and then stops the chunk's tasks with their grace. Job
//! tasks aren't in a node's report, so the node counts the chunks it still
//! runs in its answer to that sync, and it isn't drained until the count
//! is zero (#3098). The leader holds the reports and the sync answers, so
//! the API answers a drain's status there. A drain whose deadline passes with work left is timed out: the
//! node stays cordoned and the status lists what's left. Nothing is torn
//! down because a clock ran out.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::AppSpec;
use crate::config::types::Replicas;
use crate::meat::deploy_types::{
    AppRollouts, DeployConfig, REPLICA_STEPS_KEPT, ReplicaStep, StepHolder,
};
use crate::meat::types::AppId;
use crate::reporting::aggregator::AggregatedState;
use crate::reporting::types::ReportHealthStatus;

/// How long `relish drain` waits for a node to empty when no `--timeout`
/// is given.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30 * 60;

/// The longest timeout a drain may ask for. A day is far beyond any stop
/// hook; anything longer is a typo, not a plan.
pub const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// One drain, as the council holds it: who started it, when, how long it
/// may take, and whether it may stop what can't move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainRecord {
    /// Who started it: the name of the operator's token
    /// ([`crate::cluster::cordon::operator_setter`]), or `OS rollout <id>`.
    pub set_by: String,
    /// Whose drain it is: an operator's, or an OS rollout's (#661), which
    /// the council writes and ends with the rollout.
    pub owner: DrainOwner,
    /// When it started, on the clock of the node that took the request.
    pub started_at_unix_secs: u64,
    /// How long it may take before its status says it timed out.
    pub timeout_secs: u64,
    /// Whether it stops the workloads that block it, and the replicas
    /// that wait for a node when it's applied (`--force`).
    pub force: bool,
    /// What a forced drain stopped instead of moving, written in the same
    /// entry that forced it. Each stays stopped until the node is
    /// uncordoned, or a restore, a move or a failover hands it to another
    /// node ([`end_forced_stop`]).
    pub forced_stops: Vec<ForcedStop>,
    /// Whether it moves volume apps cold (`--move-volumes`, #657): each
    /// replica with a managed volume stops, its volume travels, and it
    /// starts on another node. Off, they block the drain, as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub move_volumes: bool,
}

/// What an operator chose for a drain, beside each app's spec, that
/// decides what the drain does with the app's replicas ([`classify`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainOptions {
    /// Move volume apps cold (`--move-volumes`).
    pub move_volumes: bool,
}

impl DrainOptions {
    /// The options a drain record was started with.
    pub fn of(record: &DrainRecord) -> Self {
        Self {
            move_volumes: record.move_volumes,
        }
    }
}

/// Whose a drain is. An enum, not a prefix of `set_by`: an operator's
/// principal can be any text, an OIDC `sub` included (the review of #3106).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DrainOwner {
    /// `relish drain`.
    Operator,
    /// The OS rollout `rollout_id`, which drains each node it holds.
    OsRollout { rollout_id: String },
}

impl DrainRecord {
    /// Whether an OS rollout, this one or an earlier run's, owns it.
    pub fn owned_by_os_rollout(&self) -> bool {
        matches!(self.owner, DrainOwner::OsRollout { .. })
    }

    /// When its status turns to timed out.
    pub fn deadline_unix_secs(&self) -> u64 {
        self.started_at_unix_secs.saturating_add(self.timeout_secs)
    }
}

/// A replica a forced drain stopped rather than moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForcedStop {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Why it couldn't move.
    pub blocker: Blocker,
    /// The scheduler's reason, for a replica stopped because no node could
    /// take its replacement ([`Blocker::NoNode`], #3227); `None` for one
    /// whose data is on the node.
    pub reason: Option<crate::meat::types::UnplacedReason>,
    /// How many replicas the app wanted when the drain stopped this one.
    /// A scale-down below it retires stopped replicas before running ones
    /// (review of #3227): see [`held_stops`].
    pub replicas_at_stop: u32,
}

impl ForcedStop {
    /// Whether no other node could take the replica ([`Blocker::NoNode`]),
    /// so its app runs one short while the drain holds it stopped. The
    /// other stops leave data behind on the node.
    pub fn runs_short(&self) -> bool {
        self.blocker == Blocker::NoNode
    }

    /// Why the drain stopped it and didn't move it, after `it`: `keeps its
    /// data in a managed volume on this node`, or `had no other node that
    /// could take it (no node that can run it has room)`.
    pub fn why(&self) -> String {
        match (self.blocker, self.reason) {
            (Blocker::NoNode, Some(reason)) => {
                format!("had no other node that could take it ({reason})")
            }
            (Blocker::NoNode, None) => "had no other node that could take it".to_string(),
            (blocker, _) => blocker.to_string(),
        }
    }
}

/// Why a workload can't move off a draining node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocker {
    /// It keeps data in a managed volume on the node. Moving it cold is
    /// #657; until then it waits for the node.
    ManagedVolume,
    /// It bind-mounts a path from the node's own disk.
    HostPath,
    /// It could move, but the scheduler finds no other node that can take
    /// it (#3227). A drain waits for such a replica
    /// ([`WaitingWorkload`]); this is the blocker of one a forced drain
    /// stopped.
    NoNode,
}

impl Blocker {
    /// Whether a replica stopped for this reason leaves data behind on the
    /// node, so its volumes there deserve a last snapshot (#3367). No
    /// wildcard arm: a new blocker has to say which it is.
    pub fn leaves_data(self) -> bool {
        match self {
            Blocker::ManagedVolume | Blocker::HostPath => true,
            // It had no data here to lose, only nowhere to go (#3227).
            Blocker::NoNode => false,
        }
    }
}

impl fmt::Display for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Blocker::ManagedVolume => "keeps its data in a managed volume on this node",
            Blocker::HostPath => "keeps its data in a host path on this node",
            Blocker::NoNode => "has no other node that can take it",
        })
    }
}

/// What a drain does with an app's replica on the draining node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppDrain {
    /// It restarts elsewhere: surge a replacement, then stop it.
    Moves,
    /// A daemon set's copy: it stays.
    Stays,
    /// Its data is on the node: the drain waits for it, by name.
    Blocked(Blocker),
    /// Its data is in a managed volume, and the drain moves it cold
    /// (#657): the leader requests a move that stops it, carries its
    /// volume and starts it on another node. The drain waits for the move.
    ColdMoves,
}

/// How a drain started with `options` treats `spec`'s replicas. A volume
/// app moves cold only when the drain opted in; a host path never moves.
// TODO(#659): an app's `[app.x.move]` policy (mode = cold) also makes a
// volume app `ColdMoves` once it exists.
pub fn classify(spec: &AppSpec, options: DrainOptions) -> AppDrain {
    if matches!(spec.replicas, Replicas::DaemonSet) {
        return AppDrain::Stays;
    }
    let managed = crate::cluster::orchestrate::has_managed_volume(spec);
    let host_path = crate::cluster::orchestrate::has_host_path_volume(spec);
    if managed && options.move_volumes && !host_path {
        return AppDrain::ColdMoves;
    }
    if managed && !options.move_volumes {
        return AppDrain::Blocked(Blocker::ManagedVolume);
    }
    if host_path {
        return AppDrain::Blocked(Blocker::HostPath);
    }
    AppDrain::Moves
}

/// Whether a drain moves `spec`'s replicas by surging a replacement first
/// ([`AppDrain::Moves`]). A drain's options never change this: they decide
/// only what happens to a volume app, which never surges.
pub fn surges(spec: &AppSpec) -> bool {
    classify(spec, DrainOptions::default()) == AppDrain::Moves
}

/// One replica of a moving app still on the draining node, and whether
/// its node reports it serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leaving {
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Whether it's serving (running and healthy).
    pub serving: bool,
}

/// Which leaving replicas may stop this pass.
///
/// `serving_staying` counts the app's other replicas that are serving now;
/// a replacement placed this pass hasn't started, so it isn't one.
/// `floor` is the app's availability budget: the fewest serving replicas
/// it may have. `must_keep` is how many leaving replicas have no
/// replacement placed at all (no room elsewhere): that many stay whatever
/// the budget says, as the scheduler keeps a stranded replica.
///
/// A leaving replica that isn't serving adds nothing, so it may stop. A
/// serving one may stop only while the app keeps at least `floor` serving
/// replicas without it. So the serving count after the stops is never
/// below `floor`, or below what it was, whichever is lower.
pub fn releasable(
    leaving: &[Leaving],
    serving_staying: usize,
    floor: usize,
    must_keep: usize,
) -> BTreeSet<u32> {
    let may_stop = leaving.len().saturating_sub(must_keep);
    release_order(leaving, serving_staying, floor, may_stop)
        .into_iter()
        .map(|leaving| leaving.ordinal)
        .collect()
}

/// [`releasable`]'s rule, in the order the replicas stop: at most
/// `may_stop` of `candidates`, and no serving one once the app, with
/// `serving_other` serving replicas besides them, is down to `floor`.
fn release_order(
    candidates: &[Leaving],
    serving_other: usize,
    floor: usize,
    may_stop: usize,
) -> Vec<Leaving> {
    let mut order: Vec<Leaving> = candidates.to_vec();
    // Stop the ones that serve nothing first, then the highest ordinals.
    order.sort_by_key(|leaving| (leaving.serving, std::cmp::Reverse(leaving.ordinal)));
    let mut serving = serving_other + candidates.iter().filter(|leaving| leaving.serving).count();
    let mut released = Vec::new();
    for candidate in order {
        if released.len() >= may_stop {
            break;
        }
        if candidate.serving {
            if serving <= floor {
                break;
            }
            serving -= 1;
        }
        released.push(candidate);
    }
    released
}

/// What a drain may spend of an app's availability: its own `[deploy]`
/// table's `max_unavailable`, not the one its node rolls it out with.
/// `DeployConfig::for_app` lets a host app with a port go one below its
/// count, since its replacement can't start beside it on the same node, but
/// a drain's replacement starts on another node (the review of #3090).
pub fn drain_budget(spec: &AppSpec) -> u32 {
    spec.deploy
        .as_ref()
        .map(DeployConfig::from_spec)
        .unwrap_or_default()
        .max_unavailable
}

/// What an app's other steps spend of its `max_unavailable` as a drain
/// sees it (#3098): the rollout's steps in flight (`roll_unavailable`) and
/// the replica steps a drain doesn't hold. A drain's own steps aren't in
/// it: the replicas they stop are already missing from the serving count
/// the drain plans from.
///
/// This counts some unavailability twice, on purpose. A rollout step
/// that has already taken its replica down is here as a step and is also
/// missing from the serving count the floor is checked against. The
/// leader can't tell a step that has acted from one that hasn't, so it
/// charges both: the drain may wait a tick or two longer than a perfect
/// ledger would make it, and never stops a replica early.
fn spent_elsewhere(rollouts: Option<&AppRollouts>, roll_unavailable: u32) -> u32 {
    rollouts
        .into_iter()
        .flat_map(|rollouts| &rollouts.relocating)
        .filter(|step| step.holder != StepHolder::Drain)
        .fold(roll_unavailable, |sum, step| {
            sum.saturating_add(step.unavailable)
        })
}

/// The fewest serving replicas a drain may leave an app that wants `want`:
/// its count less what's left of `max_unavailable` once the app's other
/// steps have spent `spent` of it.
fn floor(want: usize, max_unavailable: u32, spent: u32) -> usize {
    let left = max_unavailable.saturating_sub(spent);
    want.saturating_sub(usize::try_from(left).unwrap_or(usize::MAX))
}

/// Whether `rollouts` holds a drain's step for `ordinal` leaving `node`.
fn has_drain_step(rollouts: Option<&AppRollouts>, ordinal: u32, node: &str) -> bool {
    rollouts
        .and_then(|rollouts| rollouts.replica_step(ordinal))
        .is_some_and(|step| step.holder == StepHolder::Drain && step.from == node)
}

/// Which leaving replicas the scheduling pass stops (#3098): those that
/// hold a drain's committed step in `rollouts`, and that [`releasable`]'s
/// rule still lets go. Each entry of `leaving` is a replica and the node
/// it's on.
///
/// The step is the leader's leave, committed before the pass, so a
/// rollout planned in the same tick has counted it. The rule is checked
/// again because the pass may see newer reports than the planner did. Its
/// floor rises by what the app's other steps spend: a rollout that may
/// take one replica down leaves a drain one fewer to stop early. A
/// leaving replica with no step yet counts as one that stays.
///
/// An app that wants no replica at all (it's stopped) has nothing to keep
/// serving, so every leaving replica stops, step or none.
pub fn stoppable(
    leaving: &[(Leaving, &str)],
    rollouts: Option<&AppRollouts>,
    serving_staying: usize,
    want: usize,
    max_unavailable: u32,
    must_keep: usize,
) -> BTreeSet<u32> {
    if want == 0 {
        return leaving.iter().map(|(replica, _)| replica.ordinal).collect();
    }
    let (stepped, waiting): (Vec<_>, Vec<_>) = leaving
        .iter()
        .partition(|(replica, node)| has_drain_step(rollouts, replica.ordinal, node));
    let stepped: Vec<Leaving> = stepped.into_iter().map(|(replica, _)| replica).collect();
    let serving_other = serving_staying
        + waiting
            .iter()
            .filter(|(replica, _)| replica.serving)
            .count();
    let roll = rollouts.map_or(0, AppRollouts::roll_unavailable_in_flight);
    let floor = floor(want, max_unavailable, spent_elsewhere(rollouts, roll));
    let may_stop = leaving.len().saturating_sub(must_keep);
    release_order(&stepped, serving_other, floor, may_stop)
        .into_iter()
        .map(|replica| replica.ordinal)
        .collect()
}

/// One committed replica of an app, as the step planner reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaView {
    /// The replica's ordinal.
    pub ordinal: u32,
    /// The node it's committed to.
    pub node: String,
    /// Whether its node's fresh report shows it serving, or `None` with no
    /// fresh report from the node.
    pub serving: Option<bool>,
}

/// What [`plan_app_steps`] plans one app's replica steps from.
#[derive(Debug, Clone, Copy)]
pub struct StepInputs<'a> {
    /// How many replicas the app should run.
    pub want: usize,
    /// What a drain may spend of the app's availability ([`drain_budget`]).
    pub max_unavailable: u32,
    /// Whether a drain moves the app's replicas ([`AppDrain::Moves`]).
    pub moves: bool,
    /// What the rollout's steps in flight spend of `max_unavailable`, once
    /// this tick's rollout advance has applied.
    pub roll_unavailable: u32,
    /// The app's rollout record, with the replica steps held.
    pub rollouts: Option<&'a AppRollouts>,
    /// The app's committed replicas.
    pub replicas: &'a [ReplicaView],
    /// The nodes being drained.
    pub draining: &'a BTreeSet<String>,
    /// The leader's clock, in milliseconds since the Unix epoch.
    pub now_unix_ms: u64,
}

/// One app's change to its replica steps this tick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepPlan {
    /// Steps to grant.
    pub relocate: Vec<ReplicaStep>,
    /// Ordinals whose step is released.
    pub relocated: Vec<u32>,
}

impl StepPlan {
    /// Whether the plan changes nothing.
    pub fn is_empty(&self) -> bool {
        self.relocate.is_empty() && self.relocated.is_empty()
    }
}

/// Plan the drain steps of one app (#3098): which to release, and which
/// leaving replicas get one.
///
/// **Grant.** A replica on a draining node with no step gets one when
/// [`releasable`]'s rule lets it stop: it has a replacement placed, and
/// the app keeps its floor without it. The floor is the app's count less
/// what's left of `max_unavailable` after the rollout's steps and other
/// holders' steps. A replica that already holds a drain's step counts as
/// stopped, whether its node has stopped it or not. The step spends 1 of
/// `max_unavailable` when its stop leaves the app short of its count, and
/// 0 when the replacement already serves. A step that spends is granted
/// only while every step in the ledger, with it, stays within
/// `max_unavailable`. A replica reported not serving costs nothing to
/// stop, so the budget can't bound how many go at once; when the app is
/// already down by its budget or more, they get a step one at a time, and
/// only while no other drain step is held, so a health check that flaps
/// on a whole node doesn't stop every replica there together.
///
/// **Release.** A drain's step is released when the drain has ended, or
/// the app no longer moves or wants no replica. One that spends nothing is
/// released once the pass has dropped its replica. One that spends 1 is
/// held after that for as long as the app is short of its count by it:
/// the steps still spending never number more than the replicas the app is
/// short of, and the oldest are released first. No clock ends a step, so a
/// drain past its timeout changes nothing here.
pub fn plan_app_steps(inputs: &StepInputs<'_>) -> StepPlan {
    let StepInputs {
        want,
        max_unavailable,
        moves,
        roll_unavailable,
        rollouts,
        replicas,
        draining,
        now_unix_ms,
    } = *inputs;
    let held: &[ReplicaStep] = rollouts
        .map(|rollouts| rollouts.relocating.as_slice())
        .unwrap_or_default();
    let mut plan = StepPlan::default();
    if held.is_empty() && !replicas.iter().any(|r| draining.contains(&r.node)) {
        return plan;
    }

    // Sort the replicas: the ones a drain may still give a step, the ones
    // that hold a drain's step already (as good as stopped), and the rest.
    let mut candidates: Vec<Leaving> = Vec::new();
    let (mut staying, mut on_draining, mut stepped, mut serving_other) =
        (0usize, 0usize, 0usize, 0usize);
    for replica in replicas {
        let leaving = draining.contains(&replica.node);
        if leaving {
            on_draining += 1;
        } else {
            staying += 1;
        }
        if leaving && has_drain_step(rollouts, replica.ordinal, &replica.node) {
            stepped += 1;
            continue;
        }
        // A leaving replica serves unless its node's fresh report says it
        // doesn't; one that stays serves only when its node says so.
        let serving = replica.serving.unwrap_or(leaving);
        let has_step = held.iter().any(|step| step.ordinal == replica.ordinal);
        if leaving && !has_step {
            candidates.push(Leaving {
                ordinal: replica.ordinal,
                serving,
            });
        } else if serving {
            serving_other += 1;
        }
    }
    let serving_now = serving_other + candidates.iter().filter(|c| c.serving).count();

    let over = !moves || want == 0;
    let placed = |step: &ReplicaStep| {
        replicas
            .iter()
            .any(|replica| replica.ordinal == step.ordinal && replica.node == step.from)
    };
    // What the steps of replicas still placed spend, and the steps of
    // replicas already stopped that spend something.
    let mut pending_cost = 0u32;
    let mut paid: Vec<&ReplicaStep> = Vec::new();
    for step in held.iter().filter(|s| s.holder == StepHolder::Drain) {
        if over || !draining.contains(&step.from) {
            plan.relocated.push(step.ordinal);
        } else if placed(step) {
            pending_cost = pending_cost.saturating_add(step.unavailable);
        } else if step.unavailable == 0 {
            plan.relocated.push(step.ordinal);
        } else {
            paid.push(step);
        }
    }
    let shortfall = u32::try_from(want.saturating_sub(serving_now)).unwrap_or(u32::MAX);
    let room = shortfall.saturating_sub(pending_cost);
    paid.sort_by_key(|step| (step.granted_at_unix_ms, step.ordinal));
    let mut spending = paid
        .iter()
        .fold(0u32, |sum, step| sum.saturating_add(step.unavailable));
    for step in paid {
        if spending <= room {
            break;
        }
        plan.relocated.push(step.ordinal);
        spending = spending.saturating_sub(step.unavailable);
    }
    if over {
        return plan;
    }

    let spent = spent_elsewhere(rollouts, roll_unavailable);
    let floor = floor(want, max_unavailable, spent);
    // What the drain's steps may still spend. The floor alone isn't
    // enough: a step granted earlier keeps its price until it's released,
    // even when a replica has come back since and its stop would now cost
    // nothing. A new step that spends on top of it would put the ledger
    // over the budget, so it waits for the pass to use the first one.
    let mut left = max_unavailable
        .saturating_sub(spent)
        .saturating_sub(pending_cost)
        .saturating_sub(spending);
    let must_keep = want.saturating_sub(staying);
    let may_stop = on_draining
        .saturating_sub(must_keep)
        .saturating_sub(stepped)
        .min(REPLICA_STEPS_KEPT.saturating_sub(held.len() - plan.relocated.len()));
    let surge = u32::from(replicas.len() > want);
    let mut serving = serving_now;
    // Whether the app is already down by its budget or more, and whether a
    // drain step is held or granted: the two conditions under which a
    // replica reported not serving waits its turn.
    let at_budget = shortfall.saturating_add(spent) >= max_unavailable;
    let drain_steps = held
        .iter()
        .filter(|step| step.holder == StepHolder::Drain)
        .count();
    let mut alone = drain_steps == plan.relocated.len();
    for candidate in release_order(&candidates, serving_other, floor, may_stop) {
        if !candidate.serving && at_budget && !alone {
            continue;
        }
        let unavailable = if candidate.serving {
            serving -= 1;
            u32::from(serving < want)
        } else {
            0
        };
        if unavailable > left {
            break;
        }
        left -= unavailable;
        let Some(replica) = replicas
            .iter()
            .find(|replica| replica.ordinal == candidate.ordinal)
        else {
            continue;
        };
        alone = false;
        plan.relocate.push(ReplicaStep {
            ordinal: candidate.ordinal,
            from: replica.node.clone(),
            holder: StepHolder::Drain,
            unavailable,
            surge,
            granted_at_unix_ms: now_unix_ms,
        });
    }
    plan
}

/// The draining nodes a drain is moving the app's replicas off right now
/// (the review of #3124): those with a replica that holds a drain's step,
/// and, once at least one replacement is placed off the draining nodes,
/// every draining node with a replica. A draining node whose replica has
/// nowhere to go isn't one: that replica stays until there's room, so a
/// rollout rolls it where it is instead of waiting for a move that isn't
/// happening.
pub fn emptying(
    want: usize,
    rollouts: Option<&AppRollouts>,
    replicas: &[ReplicaView],
    draining: &BTreeSet<String>,
) -> BTreeSet<String> {
    let on_draining = replicas
        .iter()
        .filter(|replica| draining.contains(&replica.node))
        .count();
    let staying = replicas.len() - on_draining;
    let replaced = want.saturating_sub(staying) < on_draining;
    replicas
        .iter()
        .filter(|replica| draining.contains(&replica.node))
        .filter(|replica| replaced || has_drain_step(rollouts, replica.ordinal, &replica.node))
        .map(|replica| replica.node.clone())
        .collect()
}

/// [`emptying`] for `app` as the council's desired state has it at
/// `now_unix_secs`, each node with when its drain started. A drain past
/// its deadline isn't in it: it has stopped promising to finish, so
/// nothing waits for it.
pub fn nodes_being_emptied(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    now_unix_secs: u64,
) -> Vec<(String, u64)> {
    if desired.drains.is_empty() {
        return Vec::new();
    }
    let Some(spec) = desired.apps.get(app) else {
        return Vec::new();
    };
    let Some(want) = wanted_replicas(desired, app, spec) else {
        return Vec::new();
    };
    if !surges(spec) {
        return Vec::new();
    }
    let draining: BTreeSet<String> = desired.drains.keys().cloned().collect();
    let replicas: Vec<ReplicaView> = desired
        .scheduling
        .get(app)
        .into_iter()
        .flatten()
        .map(|placement| ReplicaView {
            ordinal: placement.ordinal,
            node: placement.node_id.0.clone(),
            serving: None,
        })
        .collect();
    emptying(want, desired.rollouts.get(app), &replicas, &draining)
        .into_iter()
        .filter_map(|node| {
            let record = desired.drains.get(&node)?;
            (now_unix_secs < record.deadline_unix_secs())
                .then_some((node, record.started_at_unix_secs))
        })
        .collect()
}

/// The apps [`plan_steps`] has something to plan for: those with a
/// replica on a draining node, and those that hold a replica step. With
/// no drain and no step it's empty, so the leader reads no reports.
pub fn apps_in_motion(desired: &crate::council::types::DesiredState) -> BTreeSet<AppId> {
    let mut apps: BTreeSet<AppId> = desired
        .rollouts
        .iter()
        .filter(|(_, rollouts)| !rollouts.relocating.is_empty())
        .map(|(app, _)| app.clone())
        .collect();
    if desired.drains.is_empty() {
        return apps;
    }
    for (app, placements) in &desired.scheduling {
        if placements
            .iter()
            .any(|placement| desired.drains.contains_key(&placement.node_id.0))
        {
            apps.insert(app.clone());
        }
    }
    apps
}

/// How many replicas the scheduler runs of `app`: none when it's stopped,
/// the autoscaler's count when it set one, else the spec's, less what
/// forced drains hold stopped. `None` for a daemon set.
pub(crate) fn wanted_replicas(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    spec: &AppSpec,
) -> Option<usize> {
    if desired.stopped_apps.contains(app) {
        return Some(0);
    }
    let replicas = declared_replicas(desired, app, spec)? as usize;
    Some(replicas - held_stop_count(desired, app, replicas))
}

/// How many replicas `app` asks for: the autoscaler's count when it set
/// one, else the spec's. `None` for a daemon set.
pub(crate) fn declared_replicas(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    spec: &AppSpec,
) -> Option<u32> {
    let key = app.to_string();
    let scaled = desired
        .autoscale_overrides
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, replicas)| *replicas);
    match (scaled, spec.replicas) {
        (Some(replicas), _) => Some(replicas),
        (None, Replicas::Fixed(replicas)) => Some(replicas),
        (None, Replicas::DaemonSet) => None,
    }
}

/// Plan `app`'s drain steps from the council's desired state and the
/// nodes' reports as of `now` ([`plan_app_steps`] holds the rule).
/// `roll_unavailable` is what the app's rollout steps spend once this
/// tick's rollout advance has applied, so the two plans of one tick don't
/// each spend the budget.
pub fn plan_steps(
    desired: &crate::council::types::DesiredState,
    reports: &AggregatedState,
    app: &AppId,
    spec: &AppSpec,
    roll_unavailable: u32,
    now: tokio::time::Instant,
    now_unix_ms: u64,
) -> StepPlan {
    let draining: BTreeSet<String> = desired.drains.keys().cloned().collect();
    let replicas: Vec<ReplicaView> = desired
        .scheduling
        .get(app)
        .into_iter()
        .flatten()
        .map(|placement| {
            let node = &placement.node_id;
            let report = reports
                .reports
                .get(node)
                .filter(|_| reports.report_is_fresh_at(node, now));
            let serving = report.map(|report| {
                report.running_apps.iter().any(|instance| {
                    instance.app_name == app.name
                        && instance.namespace == app.namespace
                        && instance.instance_id == placement.ordinal
                        && instance.health_status == ReportHealthStatus::Healthy
                })
            });
            ReplicaView {
                ordinal: placement.ordinal,
                node: node.0.clone(),
                serving,
            }
        })
        .collect();
    let want = wanted_replicas(desired, app, spec);
    plan_app_steps(&StepInputs {
        want: want.unwrap_or(0),
        max_unavailable: drain_budget(spec),
        moves: want.is_some() && surges(spec),
        roll_unavailable,
        rollouts: desired.rollouts.get(app),
        replicas: &replicas,
        draining: &draining,
        now_unix_ms,
    })
}

/// Where a drain stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainPhase {
    /// Work is still moving or blocked, within the timeout.
    Draining,
    /// Nothing that a drain waits for is left. The node stays cordoned
    /// until `relish uncordon`.
    Drained,
    /// The timeout passed with work left. The node stays cordoned, the
    /// moves carry on, and nothing blocked was stopped.
    TimedOut,
}

impl fmt::Display for DrainPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DrainPhase::Draining => "draining",
            DrainPhase::Drained => "drained",
            DrainPhase::TimedOut => "timed out",
        })
    }
}

/// One replica a drain still waits for, or one it leaves alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainWorkload {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
}

/// A replica a drain would move, whose replacement no node can take
/// (#3218): it keeps running where it is, and holds the drain, until a node
/// can take one. The reason is the scheduler's own, from the council's
/// record of the app being short ([`Unschedulable`](crate::meat::types::Unschedulable)),
/// so every reader of a drain gives the same one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingWorkload {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Why the scheduler found no node for a replacement.
    pub reason: crate::bun::diagnostics::Reported<crate::meat::types::UnplacedReason>,
    /// The app's `required` placement labels, when the reason is that no
    /// node has them; empty otherwise.
    pub required: Vec<String>,
}

impl WaitingWorkload {
    /// The scheduler's reason, with the labels it looked for when they're
    /// the reason: `no ready node has its required labels (zone=a)`.
    pub fn why(&self) -> String {
        if self.required.is_empty() {
            self.reason.to_string()
        } else {
            format!("{} ({})", self.reason, self.required.join(", "))
        }
    }
}

/// `no node can take a replacement: no ready node has its required labels
/// (zone=a)`, as `relish drain status` and `relish wtf` say it.
impl fmt::Display for WaitingWorkload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no node can take a replacement: {}", self.why())
    }
}

/// The replicas of `app` that wait on draining nodes for a replacement no
/// node can take (#3218).
///
/// The scheduler's pass keeps a replica that has nowhere to go where it
/// is, the lowest ordinals first, and records the app as short of that
/// many. So of the app's replicas that drains would move, the lowest
/// ordinals up to the shortfall are the ones that wait; any others have a
/// replacement on its way.
///
/// The pass keeps the serving replicas with the lowest ordinals
/// ([`release_order`] stops the ones that serve nothing first, then the
/// highest ordinals). Council state doesn't say which replicas serve, so
/// this takes the lowest ordinals: the same replicas whenever every leaving
/// one serves, and always the same number.
pub(crate) fn waiting_for_a_node(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    spec: &AppSpec,
) -> Vec<WaitingWorkload> {
    let Some(short) = desired.unschedulable.get(app) else {
        return Vec::new();
    };
    // The record is as old as the scheduler's last pass. A forced drain
    // since then has stopped replicas the app no longer wants, so they
    // aren't missing, and no other replica waits in their place (#3227).
    let wanted = wanted_replicas(desired, app, spec)
        .map_or(short.wanted as usize, |now| now.min(short.wanted as usize));
    let missing = wanted.saturating_sub(short.placed as usize);
    let mut leaving: Vec<u32> = desired
        .scheduling
        .get(app)
        .into_iter()
        .flatten()
        .filter(|placement| {
            desired
                .drains
                .get(&placement.node_id.0)
                .is_some_and(|record| classify(spec, DrainOptions::of(record)) == AppDrain::Moves)
        })
        .filter(|placement| !is_forced_stop(desired, app, placement.ordinal))
        .map(|placement| placement.ordinal)
        .collect();
    leaving.sort_unstable();
    let required = match (&spec.placement, short.reason) {
        (Some(placement), crate::meat::types::UnplacedReason::NoLabelMatch) => {
            placement.required.clone()
        }
        _ => Vec::new(),
    };
    leaving
        .into_iter()
        .take(missing)
        .map(|ordinal| WaitingWorkload {
            app: app.clone(),
            ordinal,
            reason: short.reason.into(),
            required: required.clone(),
        })
        .collect()
}

/// A replica a drain moves cold (`--move-volumes`, #657), and how far its
/// move has got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdMoveWorkload {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Its move, once the leader has requested it; `None` while it waits
    /// for one (just started, or after a move that was cancelled).
    pub move_id: Option<crate::moves::MoveId>,
    /// The move's phase.
    pub phase: Option<crate::moves::MovePhase>,
    /// Where it's going.
    pub target: Option<String>,
    /// When the move entered its current phase, in milliseconds since the
    /// Unix epoch, so a move that's stuck shows from the drain's status.
    pub since_unix_ms: Option<u64>,
    /// Who asked for the move: `drain <node>` for one this drain asked for,
    /// an operator's token name for a `relish move` the drain waits on.
    pub requested_by: Option<String>,
    /// Why the move was asked for: by this drain, or by an operator.
    pub cause: Option<crate::moves::MoveCause>,
    /// Why no move has been requested yet, while `move_id` is `None`: the
    /// council's own refusal (a rollout in flight, the app's budget spent,
    /// a drain or rollout relocating it), or that the leader is still to
    /// find a node for it.
    pub waiting: Option<String>,
    /// How far the move's volumes have got, as the leader last noted it
    /// (#3178).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<crate::moves::Transfer>,
}

/// Whether a move from a draining node still holds the drain: anything but
/// completed, cancelled or released (#657 step 4 review, D1). A released
/// move has set the source's copy aside and handed the replica to ordinary
/// scheduling, so the node isn't needed for it; one waiting for recovery
/// is, and the council never forgets one of those.
fn still_on(record: &crate::moves::MoveRecord) -> bool {
    !matches!(
        record.phase,
        crate::moves::MovePhase::Completed
            | crate::moves::MovePhase::Cancelled
            | crate::moves::MovePhase::Released
    )
}

/// Why a replica a drain moves cold has no move yet, when the council
/// would take one: the leader hasn't found it a node, or is about to
/// ask. The other reasons are the council's refusals, in its own words.
pub const COLD_MOVE_FINDING_A_NODE: &str = "the leader is finding a node to move it to";

/// [`COLD_MOVE_FINDING_A_NODE`], with the labels `app` requires, which narrow
/// down the nodes that can take it. A status doesn't know the nodes' labels,
/// so it can't say that none has them; the leader's log and timeline do.
fn finding_a_node(desired: &crate::council::types::DesiredState, app: &AppId) -> String {
    let required = desired
        .apps
        .get(app)
        .and_then(|spec| spec.placement.as_ref())
        .map(|placement| placement.required.join(", "))
        .filter(|required| !required.is_empty());
    match required {
        Some(required) => format!("{COLD_MOVE_FINDING_A_NODE}, which has to have {required}"),
        None => COLD_MOVE_FINDING_A_NODE.to_string(),
    }
}

impl ColdMoveWorkload {
    /// Who asked for the replica's move, when it wasn't the drain: a drain
    /// waits on every activated move off its node, an operator's `relish
    /// move` included (#657). `None` for the drain's own move and for a
    /// replica with no move yet.
    pub fn asked_by_someone_else(&self) -> Option<&str> {
        match (&self.cause, &self.requested_by) {
            (Some(crate::moves::MoveCause::Operator), Some(by)) => Some(by),
            _ => None,
        }
    }

    /// `, requested by alice` for a move the drain didn't ask for, and
    /// nothing otherwise: what follows a move's phase wherever a drain
    /// names it.
    pub fn asked(&self) -> String {
        self.asked_by_someone_else()
            .map(|by| format!(", requested by {by}"))
            .unwrap_or_default()
    }

    /// `no move yet: <why>` for a replica whose move hasn't been requested:
    /// [`waiting`](Self::waiting), the council's refusal or
    /// [`COLD_MOVE_FINDING_A_NODE`].
    pub fn no_move_yet(&self) -> String {
        format!(
            "no move yet: {}",
            self.waiting.as_deref().unwrap_or(COLD_MOVE_FINDING_A_NODE)
        )
    }

    /// How far the replica has got: `move m4 to node-3 is source-fenced`
    /// (with [`asked`](Self::asked), and while its volumes are carried
    /// how far they are: `; the source is hashing the volumes: ...`), or
    /// [`no_move_yet`](Self::no_move_yet). `relish drain status` and
    /// `relish wtf` print it after the replica's name.
    pub fn progress(&self) -> String {
        match (self.move_id, self.phase, &self.target) {
            (Some(id), Some(phase), Some(target)) => {
                let transfer = self
                    .transfer
                    .filter(|_| phase == crate::moves::MovePhase::SourceFenced)
                    .map(|transfer| format!("; {}", transfer.describe()))
                    .unwrap_or_default();
                format!("move {id} to {target} is {phase}{}{transfer}", self.asked())
            }
            _ => self.no_move_yet(),
        }
    }

    /// `replica` on `node`, and the move that carries it off, if any: the
    /// replica's latest move from `node`, whoever asked for it, that still
    /// matters to the node ([`still_on`]).
    fn of(
        desired: &crate::council::types::DesiredState,
        replica: &crate::moves::Replica,
        node: &str,
    ) -> Self {
        let moves = &desired.moves;
        let current = moves
            .latest_for(replica)
            .filter(|record| record.source.0 == node && still_on(record));
        // With no move yet, the council's own answer to one, for any target
        // (the leader's pick needs its view of the nodes, which a status
        // computed from desired state alone doesn't have).
        let waiting = current.is_none().then(|| {
            let ask = crate::moves::MoveChange::Request {
                replica: replica.clone(),
                source: crate::meat::NodeId::new(node),
                target: crate::meat::NodeId::new(""),
                mode: crate::moves::MoveMode::Cold,
                requested_by: String::new(),
                cause: crate::moves::MoveCause::Drain {
                    node: node.to_string(),
                },
                transport: crate::moves::VolumeTransport::NodeCertificates,
                at_unix_ms: 0,
                council_id: String::new(),
                restore: None,
            };
            match moves.admissible(&ask, &crate::moves::admission(desired, &ask)) {
                Ok(()) => finding_a_node(desired, &replica.app),
                Err(refusal) => refusal.to_string(),
            }
        });
        Self {
            app: replica.app.clone(),
            ordinal: replica.ordinal,
            move_id: current.map(|record| record.id),
            phase: current.map(|record| record.phase),
            target: current.map(|record| record.target.0.clone()),
            since_unix_ms: current.map(|record| record.changed_at_unix_ms),
            requested_by: current.map(|record| record.requested_by.clone()),
            cause: current.map(|record| record.cause.clone()),
            waiting,
            transfer: current.and_then(|record| record.transfer),
        }
    }
}

/// A move off a draining node that was released after it activated (its
/// target was lost, or an operator resolved it): it doesn't hold the drain,
/// but its replica's last good copy may be the tombstone the move left on
/// this node (#657 step 4 review).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasedMove {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// The move.
    pub move_id: crate::moves::MoveId,
    /// The tombstones the move left on the node, one per volume.
    pub tombstones: Vec<TombstoneRef>,
}

impl ReleasedMove {
    /// What to tell whoever is about to do maintenance on `node`, the
    /// drained node: `released default/db replica 0 (move m4): don't wipe
    /// node-2 until you've checked db#0 has its data elsewhere; its last
    /// good copy was set aside as /data.move-tombstone-m4-e1 on node-2;
    /// `relish volumes` lists it if it's still there`. The path comes from
    /// the move's record, and nothing has looked for it on the node, so the
    /// sentence doesn't say it's there. The test is the replica's data, not
    /// its health: it runs healthy on an empty volume too. `relish drain status`, `relish wtf` and the
    /// timeline all say it in these words.
    pub fn warning(&self, node: &str) -> String {
        let copies: Vec<String> = self
            .tombstones
            .iter()
            .map(|tombstone| format!("{} on {}", tombstone.path, tombstone.node))
            .collect();
        format!(
            "released {}/{} replica {} (move {}): don't wipe {node} until you've checked {}#{} \
             has its data elsewhere; its last good copy was set aside as {}; `relish \
             volumes` lists it if it's still there",
            self.app.namespace,
            self.app.name,
            self.ordinal,
            self.move_id,
            self.app.name,
            self.ordinal,
            copies.join(", ")
        )
    }
}

/// Where a move's tombstone is: the node and the mount path `relish
/// volumes` lists it under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TombstoneRef {
    /// The node that holds it.
    pub node: String,
    /// Its path in `relish volumes` (`/data.move-tombstone-m4-e2`).
    pub path: String,
}

/// A replica that blocks the drain, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedWorkload {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// Why it can't move.
    pub blocker: Blocker,
}

/// Job work still held on the draining node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldJobWork {
    /// The run (`relish batch-status <id>`).
    pub batch_id: u64,
    /// The job's name, when the run belongs to one.
    pub job: Option<String>,
    /// How many chunks the node holds.
    pub chunks: u64,
    /// Whether the run replays at least once, so its chunks go back to the
    /// queue; a single-attempt run's are waited for.
    pub requeued: bool,
}

/// What `relish drain status` shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainStatus {
    /// The node.
    pub node: String,
    /// Where it stands.
    pub phase: DrainPhase,
    /// Who started it.
    pub set_by: String,
    /// Whose drain it is: an operator's, or an OS rollout's (#661).
    pub owner: DrainOwner,
    /// For an OS rollout's drain, how the rollout holds the node now
    /// (draining, paused on the drain, or updating), from the rollout's
    /// record. `None` for an operator's drain, and for a rollout's that the
    /// rollout no longer holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollout_hold: Option<crate::os::rollout::RolloutHold>,
    /// When it started.
    pub started_at_unix_secs: u64,
    /// When it times out.
    pub deadline_unix_secs: u64,
    /// Whether it stops what blocks it.
    pub force: bool,
    /// Whether it moves volume apps cold (`--move-volumes`).
    pub move_volumes: bool,
    /// Replicas still on the node that will move: each has a replacement
    /// starting, or is waiting for the app's budget.
    pub moving: Vec<DrainWorkload>,
    /// Replicas that would move, but whose replacement no node can take
    /// (#3218): each stays, and holds the drain, until a node can.
    pub waiting: Vec<WaitingWorkload>,
    /// Replicas the drain moves cold (`--move-volumes`): each listed until
    /// its move completes, including after it has activated, and while it
    /// waits for recovery (the drain doesn't finish then).
    pub moving_cold: Vec<ColdMoveWorkload>,
    /// Moves off the node that were released after they activated: they
    /// don't hold the drain, but don't wipe the node until someone has
    /// checked each replica has its data elsewhere, as its last good copy
    /// may be the tombstone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub released: Vec<ReleasedMove>,
    /// Replicas that block the drain.
    pub blocked: Vec<BlockedWorkload>,
    /// Replicas the drain stopped because it was forced. Not moved: their
    /// data is still on the node.
    pub stopped: Vec<ForcedStop>,
    /// Daemon set copies, which stay.
    pub stays: Vec<DrainWorkload>,
    /// Job work still held on the node.
    pub jobs: Vec<HeldJobWork>,
    /// Replicas the drain moved or stopped that haven't finished stopping:
    /// ones the node still reports running (the grace, a `pre_stop` hook),
    /// and ones a forced drain has recorded as stopped whose placement the
    /// leader's next scheduling pass hasn't dropped yet.
    pub stopping: Vec<DrainWorkload>,
    /// The chunks of job work the node says it still runs, by run: ones
    /// it holds, and ones the drain took back whose tasks it hasn't
    /// finished stopping (#3098). Empty when it runs none; when the leader
    /// can't say, it's empty too and `awaiting_report` is set.
    pub job_chunks_running: Vec<RunningChunks>,
    /// Whether the answer lacks a fresh report from the node, or its
    /// answer to the leader's last task sync, so it can't say yet that the
    /// node stopped what the drain moved off it. A new leader has neither
    /// for a few seconds.
    pub awaiting_report: bool,
}

/// One run's chunks a draining node still runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningChunks {
    /// The run (`relish batch-status <id>`).
    pub batch_id: u64,
    /// The job's name, when the run belongs to one the cluster still
    /// lists.
    pub job: Option<String>,
    /// How many of its chunks the node still runs.
    pub chunks: u64,
}

/// What a draining node itself last said it runs, which [`status`] checks
/// the council's state against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeActivity {
    /// The replicas in its fresh report, as app and ordinal. Job tasks
    /// aren't among them: a node reports its supervisor's instances, and
    /// tasks run outside the supervisor.
    pub replicas: Vec<DrainWorkload>,
    /// The job chunks it still runs, by run (batch id), by its answer to
    /// the leader's last task sync.
    pub job_chunks: BTreeMap<u64, u64>,
}

/// What `node` itself last said it runs, for [`status`], from the two
/// things a leader holds about it: its state report in `reports`, the
/// leader's aggregated reports, and `job_chunks`, its answer to the
/// leader's last task sync (`TaskArrayService::live_chunks_on`).
///
/// `None` when either is missing for a node that is still
/// [`NodePresence::Present`]: a report that isn't fresh counts as missing,
/// and so does a chunk count the leader can't vouch for, which is never
/// read as zero. A node that is [`NodePresence::Gone`] runs nothing, so it
/// gets an empty activity whatever is missing.
///
/// The drain's API route and anything else that waits for a node to empty
/// (an OS rollout before its reboot) build the activity here, so they
/// can't come to different answers about the same node.
pub fn node_activity(
    reports: &crate::reporting::aggregator::AggregatedState,
    node: &crate::meat::NodeId,
    job_chunks: Option<BTreeMap<u64, u64>>,
    presence: NodePresence,
) -> Option<NodeActivity> {
    let replicas = reports
        .reports
        .get(node)
        .filter(|_| reports.report_is_fresh(node))
        .map(|report| {
            report
                .running_apps
                .iter()
                .map(|instance| DrainWorkload {
                    app: AppId::new(&instance.app_name, &instance.namespace),
                    ordinal: instance.instance_id,
                })
                .collect::<Vec<_>>()
        });
    match (replicas, job_chunks) {
        (Some(replicas), Some(job_chunks)) => Some(NodeActivity {
            replicas,
            job_chunks,
        }),
        _ => (presence == NodePresence::Gone).then(NodeActivity::default),
    }
}

/// Whether a draining node could still be running what the drain moved
/// off it, when the leader has nothing fresh from it to judge by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodePresence {
    /// It may still be running its work: no evidence says it has stopped.
    /// Missing reports are waited for.
    Present,
    /// It has gone and runs nothing: gossip confirmed it dead or saw it
    /// leave, or an operator retired it.
    Gone,
}

impl NodePresence {
    /// A node's presence from `gossip`, its SWIM state as this node last
    /// saw it (`None` when the roster doesn't know the node), and
    /// `retired`, whether an operator decommissioned it.
    ///
    /// Only proof that it has gone makes a node `Gone`: `Dead`, `Left` or
    /// retired. A `Suspect` node has missed a probe, which a busy node
    /// does while it runs everything it ran before, so it is `Present`. A
    /// node the roster doesn't know is `Present` too. That is a node this
    /// leader has never heard of (it has just started, or the name is a
    /// node dead for so long the roster forgot it), and not knowing isn't
    /// proof. Its drain then waits until the node reports, or until it is
    /// decommissioned, which is the operator saying it has stopped.
    ///
    /// Every caller of [`node_activity`] gets its presence here, so no two
    /// of them can disagree about which nodes have gone.
    pub fn of(gossip: Option<crate::mustard::state::NodeState>, retired: bool) -> Self {
        use crate::mustard::state::NodeState;
        match gossip {
            _ if retired => NodePresence::Gone,
            Some(NodeState::Dead | NodeState::Left) => NodePresence::Gone,
            Some(NodeState::Alive | NodeState::Suspect) | None => NodePresence::Present,
        }
    }
}

impl DrainStatus {
    /// Whether anything is left that the drain waits for.
    pub fn has_work_left(&self) -> bool {
        !self.moving.is_empty()
            || !self.waiting.is_empty()
            || !self.moving_cold.is_empty()
            || !self.blocked.is_empty()
            || !self.jobs.is_empty()
            || !self.stopping.is_empty()
            || !self.job_chunks_running.is_empty()
            || self.awaiting_report
    }

    /// The id of the OS rollout that owns this drain, or `None` for an
    /// operator's. Every reader that words a drain asks this first: the
    /// operator's ways on (`--force`, `relish uncordon`) aren't a
    /// rollout's.
    pub fn os_rollout_id(&self) -> Option<&str> {
        match &self.owner {
            DrainOwner::Operator => None,
            DrainOwner::OsRollout { rollout_id } => Some(rollout_id),
        }
    }
}

/// The drain on `node` as the council's desired state has it at `now`, or
/// `None` when the node isn't draining.
///
/// `activity` is what the node itself last said it runs (nothing, for a
/// node that has gone, see [`NodePresence`]), or `None` when the leader lacks its
/// fresh report or its answer to the last task sync. A replica it runs
/// that isn't committed there any more is still stopping, and so is a
/// chunk it still runs; the drain isn't done until both have stopped.
pub fn status(
    desired: &crate::council::types::DesiredState,
    node: &str,
    now_unix_secs: u64,
    activity: Option<NodeActivity>,
) -> Option<DrainStatus> {
    let record = desired.drains.get(node)?;
    let options = DrainOptions::of(record);
    let mut moving = Vec::new();
    let mut waiting = Vec::new();
    let mut moving_cold = Vec::new();
    let mut blocked = Vec::new();
    let mut stays = Vec::new();
    let mut stopping = Vec::new();
    let mut apps: Vec<&AppId> = desired.scheduling.keys().collect();
    apps.sort();
    for app in apps {
        let Some(spec) = desired.apps.get(app) else {
            continue;
        };
        let mut here: Vec<u32> = desired.scheduling[app]
            .iter()
            .filter(|placement| placement.node_id.0 == node)
            .map(|placement| placement.ordinal)
            .collect();
        here.sort_unstable();
        let stranded = waiting_for_a_node(desired, app, spec);
        for ordinal in here {
            let workload = DrainWorkload {
                app: app.clone(),
                ordinal,
            };
            let forced = record
                .forced_stops
                .iter()
                .any(|stop| stop.app == *app && stop.ordinal == ordinal);
            match classify(spec, options) {
                // A replica no node could take, which a forced drain
                // stopped (#3227): stopping until the pass drops it.
                AppDrain::Moves if forced => stopping.push(workload),
                AppDrain::Moves => match stranded.iter().find(|wait| wait.ordinal == ordinal) {
                    Some(wait) => waiting.push(wait.clone()),
                    None => moving.push(workload),
                },
                AppDrain::Stays => stays.push(workload),
                AppDrain::ColdMoves if forced => stopping.push(workload),
                AppDrain::ColdMoves => moving_cold.push(ColdMoveWorkload::of(
                    desired,
                    &crate::moves::Replica {
                        app: app.clone(),
                        ordinal,
                    },
                    node,
                )),
                // A forced drain records its stops in the entry that forces
                // it, a pass before the leader drops the placements. Until
                // then the replica isn't blocked any more, and it hasn't
                // stopped: it's stopping.
                AppDrain::Blocked(_) if forced => stopping.push(workload),
                AppDrain::Blocked(blocker) => blocked.push(BlockedWorkload {
                    app: app.clone(),
                    ordinal,
                    blocker,
                }),
            }
        }
    }
    // A move off the node that has activated has placed its replica on its
    // target, but the drain waits until it completes, or for its recovery:
    // every such move, whoever asked for it and whenever (#657 step 4
    // review, D1), recognised by its source, not by any clock.
    for record in desired.moves.records.values() {
        let listed = moving_cold.iter().any(|workload: &ColdMoveWorkload| {
            workload.app == record.replica.app && workload.ordinal == record.replica.ordinal
        });
        if record.source.0 == node
            && !listed
            && record.phase.past_activation()
            && still_on(record)
            && desired
                .moves
                .latest_for(&record.replica)
                .is_some_and(|latest| latest.id == record.id)
        {
            moving_cold.push(ColdMoveWorkload::of(desired, &record.replica, node));
        }
    }
    moving_cold.sort_by(|a, b| (&a.app, a.ordinal).cmp(&(&b.app, b.ordinal)));
    // A released move off the node: still each replica's latest move, so
    // nothing since has carried it anywhere healthy.
    let released: Vec<ReleasedMove> = desired
        .moves
        .records
        .values()
        .filter(|record| {
            record.source.0 == node
                && record.phase == crate::moves::MovePhase::Released
                && record.carries_volumes
                && desired
                    .moves
                    .latest_for(&record.replica)
                    .is_some_and(|latest| latest.id == record.id)
        })
        .map(|record| ReleasedMove {
            app: record.replica.app.clone(),
            ordinal: record.replica.ordinal,
            move_id: record.id,
            tombstones: record
                .volumes
                .iter()
                .map(|volume| TombstoneRef {
                    node: node.to_string(),
                    path: format!("{volume}.move-tombstone-{}-e{}", record.id, record.epoch),
                })
                .collect(),
        })
        .collect();
    let node_id = crate::meat::NodeId::new(node);
    let jobs = desired
        .task_arrays
        .iter()
        .filter_map(|(batch_id, array)| {
            let held = array.state.held_by(&node_id)?;
            let run = desired.task_arrays.jobs().run(batch_id);
            Some(HeldJobWork {
                batch_id,
                job: run.map(|run| run.name.clone()),
                chunks: held.len(),
                requeued: run.is_none_or(|run| run.replay_unknown),
            })
        })
        .collect();
    let awaiting_report = activity.is_none();
    let activity = activity.unwrap_or_default();
    stopping.extend(activity.replicas.into_iter().filter(|running| {
        !desired
            .scheduling
            .get(&running.app)
            .is_some_and(|placements| {
                placements
                    .iter()
                    .any(|p| p.node_id.0 == node && p.ordinal == running.ordinal)
            })
    }));
    stopping.sort_by(|a, b| (&a.app, a.ordinal).cmp(&(&b.app, b.ordinal)));
    stopping.dedup();
    let mut status = DrainStatus {
        node: node.to_string(),
        phase: DrainPhase::Draining,
        set_by: record.set_by.clone(),
        owner: record.owner.clone(),
        rollout_hold: rollout_hold(desired, node, record),
        started_at_unix_secs: record.started_at_unix_secs,
        deadline_unix_secs: record.deadline_unix_secs(),
        force: record.force,
        move_volumes: record.move_volumes,
        moving,
        waiting,
        moving_cold,
        released,
        blocked,
        stopped: stops_still_held(desired, record),
        stays,
        jobs,
        stopping,
        job_chunks_running: activity
            .job_chunks
            .into_iter()
            .filter(|(_, chunks)| *chunks > 0)
            .map(|(batch_id, chunks)| RunningChunks {
                batch_id,
                job: desired
                    .task_arrays
                    .jobs()
                    .run(batch_id)
                    .map(|run| run.name.clone()),
                chunks,
            })
            .collect(),
        awaiting_report,
    };
    status.phase = if !status.has_work_left() {
        DrainPhase::Drained
    } else if now_unix_secs >= status.deadline_unix_secs {
        DrainPhase::TimedOut
    } else {
        DrainPhase::Draining
    };
    Some(status)
}

/// How the OS rollout that owns `record` holds `node` now, by the
/// council's rollout record: `None` for an operator's drain, and when the
/// rollout in the council isn't the one that owns the drain.
fn rollout_hold(
    desired: &crate::council::types::DesiredState,
    node: &str,
    record: &DrainRecord,
) -> Option<crate::os::rollout::RolloutHold> {
    let DrainOwner::OsRollout { rollout_id } = &record.owner else {
        return None;
    };
    desired
        .os_rollout
        .as_ref()
        .filter(|rollout| &rollout.rollout_id == rollout_id)?
        .hold_on(node)
}

/// The replicas a forced drain of `node` stops: every replica there whose
/// app blocks a drain, and every replica there that waits because no other
/// node can take it (#3227). Called by the state machine when it applies
/// the drain, so every replica records the same list; it reads the
/// council's state and nothing else.
///
/// The waiting ones are those [`status`] lists as waiting at that moment.
/// The scheduler records an app's shortfall a pass after a drain starts,
/// so the drain that first cordons a node finds none: a forced drain run
/// once a replica is listed stops it.
pub fn forced_stops(
    desired: &crate::council::types::DesiredState,
    node: &str,
    options: DrainOptions,
) -> Vec<ForcedStop> {
    // `live_for` leaves out a move waiting for recovery: safe, as its
    // activation placed the replica on its target, never on this node
    // (review D3, tested).
    let move_activated = |app: &AppId, ordinal: u32| {
        desired
            .moves
            .live_for(&crate::moves::Replica {
                app: app.clone(),
                ordinal,
            })
            .is_some_and(|record| record.phase.activated())
    };
    // The count each app wants now, before this drain's stops change it.
    let replicas_now = |app: &AppId| {
        desired
            .apps
            .get(app)
            .and_then(|spec| declared_replicas(desired, app, spec))
            .unwrap_or(0)
    };
    let stranded = desired.scheduling.iter().flat_map(|(app, placements)| {
        let waiting = match desired.apps.get(app) {
            Some(spec) if placements.iter().any(|p| p.node_id.0 == node) => {
                waiting_for_a_node(desired, app, spec)
            }
            _ => Vec::new(),
        };
        waiting
            .into_iter()
            .filter(|wait| {
                placements
                    .iter()
                    .any(|p| p.node_id.0 == node && p.ordinal == wait.ordinal)
            })
            .filter(|wait| !move_activated(app, wait.ordinal))
            .map(|wait| ForcedStop {
                app: wait.app,
                ordinal: wait.ordinal,
                blocker: Blocker::NoNode,
                reason: wait.reason.known(),
                replicas_at_stop: replicas_now(app),
            })
            .collect::<Vec<_>>()
    });
    let mut stops: Vec<ForcedStop> = desired
        .scheduling
        .iter()
        .filter_map(|(app, placements)| {
            // A volume app the drain moves cold is stopped in place too,
            // its data left on the node, unless its move has activated: an
            // activated move is never interrupted (#657).
            let blocker = match classify(desired.apps.get(app)?, options) {
                AppDrain::Blocked(blocker) => blocker,
                AppDrain::ColdMoves => Blocker::ManagedVolume,
                AppDrain::Moves | AppDrain::Stays => return None,
            };
            Some(
                placements
                    .iter()
                    .filter(|placement| placement.node_id.0 == node)
                    .filter(|placement| !move_activated(app, placement.ordinal))
                    .map(move |placement| ForcedStop {
                        app: app.clone(),
                        ordinal: placement.ordinal,
                        blocker,
                        reason: None,
                        replicas_at_stop: replicas_now(app),
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .chain(stranded)
        .collect();
    stops.sort_by(|a, b| (&a.app, a.ordinal).cmp(&(&b.app, b.ordinal)));
    stops
}

/// The node the leader chose for a drain's cold move, and what it chose
/// from (#659): the evidence of a `placement.move_target` decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetChoice {
    /// The draining node the replica leaves.
    pub draining: String,
    /// The replica.
    pub replica: crate::moves::Replica,
    /// The node chosen.
    pub target: crate::meat::NodeId,
    /// How many placements the chosen node holds.
    pub placements: usize,
    /// How many nodes the leader chose among, the chosen one included. A
    /// node that sits out ([`Self::sat_out`]) isn't counted.
    pub admissible: usize,
    /// The next node in line, when there is one.
    pub runner_up: Option<crate::meat::NodeId>,
    /// The node that could take the replica but sat this request out,
    /// because the replica's last move was cancelled to it. Empty when it
    /// was the only node left, and so was chosen.
    pub sat_out: Vec<crate::meat::NodeId>,
}

/// The cold moves the leader should request this pass for drains started
/// with `--move-volumes` (#657): one per app at a time, for each replica of
/// a volume app on a draining node that no move holds yet and the drain
/// hasn't stopped. Each goes to a node that gossip calls alive, isn't
/// draining or retired and holds no replica of the app (a managed volume
/// belongs to its app on each node), and that the scheduler judges can run
/// one more replica, as it judges an operator's move
/// ([`crate::cluster::orchestrate::move_fit`]: labels, readiness, cordons
/// and room, with every committed placement and move reserved); the one
/// with the fewest placements, then by name, and one that refused this
/// replica's move during this drain (a cancelled move to it) only when
/// it's the only one left.
/// The move's `cause` says which drain asked, so `GET /v1/moves` tells a
/// drain's move from an operator's.
pub fn cold_move_requests(
    desired: &crate::council::types::DesiredState,
    cache: &crate::meat::cluster_state::ClusterStateCache,
    alive: &std::collections::HashSet<crate::meat::NodeId>,
    transport: crate::moves::VolumeTransport,
    requires_dns: bool,
    now_unix_ms: u64,
) -> Vec<crate::moves::MoveChange> {
    cold_move_plan(desired, cache, alive, transport, requires_dns, now_unix_ms).requests
}

/// What the leader does this pass for drains that move volumes: the moves
/// it requests ([`cold_move_requests`]), and the replicas that wait, each
/// with why, for the leader to log once and for readers to show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColdMovePlan {
    /// The moves to request.
    pub requests: Vec<crate::moves::MoveChange>,
    /// Why each request's target, one per request and in the same order
    /// (#659).
    pub choices: Vec<TargetChoice>,
    /// The replicas that wait, and why.
    pub waiting: Vec<ColdMoveWait>,
}

/// A replica a drain would move cold, and why it waits this pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdMoveWait {
    /// The draining node the replica is on.
    pub draining: String,
    /// The replica.
    pub replica: crate::moves::Replica,
    /// The node the leader would have moved it to, when the council would
    /// refuse that move; `None` when no node can take the replica.
    pub target: Option<crate::meat::NodeId>,
    /// Why: no node can take it, or the council's own refusal (a rollout
    /// in flight, the app's budget spent, a drain or rollout relocating
    /// it).
    pub reason: String,
}

/// [`cold_move_requests`], with the choice behind each target and the
/// replicas that wait and why.
pub fn cold_move_plan(
    desired: &crate::council::types::DesiredState,
    cache: &crate::meat::cluster_state::ClusterStateCache,
    alive: &std::collections::HashSet<crate::meat::NodeId>,
    transport: crate::moves::VolumeTransport,
    requires_dns: bool,
    now_unix_ms: u64,
) -> ColdMovePlan {
    let mut plan = ColdMovePlan::default();
    let mut asked: BTreeSet<AppId> = BTreeSet::new();
    if !desired
        .drains
        .values()
        .any(|record| DrainOptions::of(record).move_volumes)
    {
        return plan;
    }
    // Each target is judged as the scheduler judges a move's (#3099): with
    // every committed placement and every move moving in reserved, and each
    // move this pass requests reserved as it goes. A target that can't run
    // the replica would end the move `recovery-required`, which needs an
    // operator; a drain should never make one.
    let mut reserved = cache.clone();
    crate::cluster::orchestrate::reserve_for_moves(&mut reserved, desired);
    let placements_on = |node: &crate::meat::NodeId| -> usize {
        desired
            .scheduling
            .values()
            .flatten()
            .filter(|placement| &placement.node_id == node)
            .count()
    };
    for (node, record) in &desired.drains {
        let options = DrainOptions::of(record);
        if !options.move_volumes {
            continue;
        }
        for (app, placements) in &desired.scheduling {
            let Some(spec) = desired.apps.get(app) else {
                continue;
            };
            if classify(spec, options) != AppDrain::ColdMoves || asked.contains(app) {
                continue;
            }
            // One move of an app at a time from the leader: the council
            // admits each against the app's budget anyway (#3124).
            if desired.moves.live().any(|live| &live.replica.app == app) {
                continue;
            }
            for placement in placements.iter().filter(|p| &p.node_id.0 == node) {
                let replica = crate::moves::Replica {
                    app: app.clone(),
                    ordinal: placement.ordinal,
                };
                let stopped = record
                    .forced_stops
                    .iter()
                    .any(|stop| stop.app == *app && stop.ordinal == placement.ordinal);
                if stopped || desired.moves.holds(&replica) {
                    continue;
                }
                // The node the replica's last move was cancelled to sits out
                // one request: a refusal (vet, a full disk) is likely to
                // repeat at once, a passing failure isn't, and with every
                // node tried in turn the drain never stops asking
                // (#657 step 4 review).
                let refused = |target: &crate::meat::NodeId| {
                    desired.moves.latest_for(&replica).is_some_and(|last| {
                        &last.target == target && last.phase == crate::moves::MovePhase::Cancelled
                    })
                };
                // A node whose own replica hasn't come back to its volume yet
                // can't take another's (#3488).
                let homes = crate::cluster::orchestrate::homes_by_ordinal(desired, app, spec);
                let mut candidates: Vec<&crate::meat::NodeId> = cache
                    .nodes()
                    .map(|candidate| &candidate.node_id)
                    .filter(|candidate| **candidate != placement.node_id)
                    .filter(|candidate| alive.contains(*candidate))
                    .filter(|candidate| !desired.drains.contains_key(&candidate.0))
                    .filter(|candidate| {
                        !desired
                            .security_state
                            .crl
                            .retired_nodes
                            .contains_key(&candidate.0)
                    })
                    .filter(|candidate| !placements.iter().any(|p| &p.node_id == *candidate))
                    .filter(|candidate| !homes.values().any(|home| home == *candidate))
                    .collect();
                if candidates.is_empty() {
                    plan.waiting.push(ColdMoveWait {
                        draining: node.clone(),
                        replica,
                        target: None,
                        reason: "no node can take it: every other node is down, draining, \
                                 retired or already holds the app"
                            .to_string(),
                    });
                    continue;
                }
                // The emptiest that fits, and the one that just refused only
                // when it's the only one left.
                candidates.sort_by_key(|candidate| {
                    (refused(candidate), placements_on(candidate), &candidate.0)
                });
                // Every candidate is judged, not only up to the first that
                // fits: the rest are the evidence of the choice (#659).
                let mut unfit = Vec::new();
                let mut fitting: Vec<crate::meat::NodeId> = Vec::new();
                for candidate in candidates {
                    match crate::cluster::orchestrate::reserved_move_fit(
                        &reserved,
                        desired,
                        requires_dns,
                        app,
                        candidate,
                    ) {
                        Ok(()) => fitting.push(candidate.clone()),
                        Err(refusal) => unfit.push(refusal.to_string()),
                    }
                }
                // Who sat out, and who was next in line.
                let sat_out: Vec<crate::meat::NodeId> = fitting
                    .iter()
                    .skip(1)
                    .filter(|candidate| refused(candidate))
                    .cloned()
                    .collect();
                let runner_up = fitting
                    .get(1)
                    .filter(|candidate| !refused(candidate))
                    .cloned();
                let Some(target) = fitting.first().cloned() else {
                    plan.waiting.push(ColdMoveWait {
                        draining: node.clone(),
                        replica,
                        target: None,
                        reason: format!("no node can take it: {}", unfit.join("; ")),
                    });
                    continue;
                };
                let request = crate::moves::MoveChange::Request {
                    replica: replica.clone(),
                    source: placement.node_id.clone(),
                    target: target.clone(),
                    mode: crate::moves::MoveMode::Cold,
                    requested_by: format!("drain {node}"),
                    cause: crate::moves::MoveCause::Drain { node: node.clone() },
                    transport,
                    at_unix_ms: now_unix_ms,
                    // The council keeps the first id it admits (#3099), as
                    // for a move the API proposes.
                    council_id: format!("{:032x}", rand::random::<u128>()),
                    restore: None,
                };
                // Ask the council's own question first: a request it would
                // refuse (a rollout in flight, the app's budget spent, a
                // replica a rollout is relocating) would cost a Raft entry
                // every pass for as long as that lasts (#657 step 4 review).
                let admission = crate::moves::admission(desired, &request);
                if let Err(refusal) = desired.moves.admissible(&request, &admission) {
                    plan.waiting.push(ColdMoveWait {
                        draining: node.clone(),
                        replica,
                        target: Some(target),
                        reason: refusal.to_string(),
                    });
                    continue;
                }
                crate::cluster::orchestrate::reserve_move_target(
                    &mut reserved,
                    desired,
                    &crate::moves::Replica {
                        app: app.clone(),
                        ordinal: placement.ordinal,
                    },
                    &target,
                );
                plan.choices.push(TargetChoice {
                    draining: node.clone(),
                    replica,
                    placements: placements_on(&target),
                    admissible: fitting.len() - sat_out.len(),
                    runner_up,
                    sat_out,
                    target,
                });
                plan.requests.push(request);
                asked.insert(app.clone());
                break;
            }
        }
    }
    plan
}

/// Whether a forced drain, of any node, holds `app`'s replica `ordinal`
/// stopped.
pub(crate) fn is_forced_stop(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    ordinal: u32,
) -> bool {
    desired
        .drains
        .values()
        .flat_map(|record| &record.forced_stops)
        .any(|stop| &stop.app == app && stop.ordinal == ordinal)
}

/// Whether a forced drain holds `app`'s replica `ordinal` stopped on the
/// data in a managed volume, whatever the app's spec says now.
pub(crate) fn holds_volume_data(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    ordinal: u32,
) -> bool {
    desired
        .drains
        .values()
        .flat_map(|record| &record.forced_stops)
        .any(|stop| {
            &stop.app == app && stop.ordinal == ordinal && stop.blocker == Blocker::ManagedVolume
        })
}

/// How many of `stopped` force-stopped replicas still count against an
/// app that asks for `replicas` now and asked for `replicas_at_stop` when
/// they were stopped.
///
/// A scale-down retires stopped replicas first: going from
/// `replicas_at_stop` to `replicas` takes that many off the stops before
/// it touches a running replica. A scale-up retires none, so the app runs
/// short by every stop.
fn still_held(stopped: usize, replicas_at_stop: usize, replicas: usize) -> usize {
    let retired = replicas_at_stop.saturating_sub(replicas);
    stopped.saturating_sub(retired).min(replicas)
}

/// How many of `app`'s replicas forced drains hold stopped, across every
/// draining node, when the app asks for `replicas`. The scheduler runs the
/// app with that many fewer until
/// the node is uncordoned, so it doesn't start them again elsewhere: a
/// volume app on an empty volume, or a replica no other node could take
/// (#3227) on a node that can't take it.
pub fn held_stop_count(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    replicas: usize,
) -> usize {
    held_stops(desired, app, replicas).len()
}

/// The replicas of `app` that forced drains still hold stopped, when the
/// app asks for `replicas`.
pub fn held_stops<'a>(
    desired: &'a crate::council::types::DesiredState,
    app: &AppId,
    replicas: usize,
) -> Vec<&'a ForcedStop> {
    let mut stops: Vec<&ForcedStop> = desired
        .drains
        .values()
        .flat_map(|record| &record.forced_stops)
        .filter(|stop| &stop.app == app)
        .collect();
    // The app's count when the last of them was stopped: an earlier stop
    // a scale-down has already retired mustn't count twice.
    let at_stop = stops
        .iter()
        .map(|stop| stop.replicas_at_stop as usize)
        .max()
        .unwrap_or(0);
    // A scale-down retires the highest ordinals, as it does among running
    // replicas.
    stops.sort_by_key(|stop| stop.ordinal);
    stops.truncate(still_held(stops.len(), at_stop, replicas));
    stops
}

/// Settle every app's forced stops against the count it asks for now: drop
/// the ones a scale-down has retired, and stamp the rest with that count.
/// The council runs this after each entry it applies, so a stop retired
/// once stays retired, and all of an app's stops share one
/// `replicas_at_stop` when the next one is recorded (review of #3227).
pub fn settle_forced_stops(desired: &mut crate::council::types::DesiredState) {
    let apps: BTreeSet<AppId> = desired
        .drains
        .values()
        .flat_map(|record| &record.forced_stops)
        .map(|stop| stop.app.clone())
        .collect();
    for app in apps {
        // The count comes from replicated state only (the spec and the
        // autoscaler's override), never from live nodes or a clock, so
        // every council member settles the same way. An app that's gone
        // has its stops dropped where it's removed. A daemon set has no
        // count, and a forced drain never stops its copies, so a node
        // leaving retires nothing. `relish stop` isn't a scale-down: the
        // count is unchanged, and the stops are kept.
        let Some(replicas) = desired
            .apps
            .get(&app)
            .and_then(|spec| declared_replicas(desired, &app, spec))
        else {
            continue;
        };
        let held: BTreeSet<u32> = held_stops(desired, &app, replicas as usize)
            .iter()
            .map(|stop| stop.ordinal)
            .collect();
        for record in desired.drains.values_mut() {
            record
                .forced_stops
                .retain(|stop| stop.app != app || held.contains(&stop.ordinal));
            for stop in record
                .forced_stops
                .iter_mut()
                .filter(|stop| stop.app == app)
            {
                stop.replicas_at_stop = replicas;
            }
        }
    }
}

/// End the stop a forced drain holds on `replica`, which has just been handed
/// to another node by a move, a restore or a failover. Left on record, it
/// would have the scheduler run one fewer and stop the replica there, until
/// someone uncordoned the old node.
///
/// The council calls this in the entry that hands the replica over, not from
/// [`settle_forced_stops`]. A move that's only asked for may still be
/// cancelled, and the replica has to stay stopped until it's decided; and the
/// list of moves can't say whether one came before the stop or after it.
pub fn end_forced_stop(
    desired: &mut crate::council::types::DesiredState,
    replica: &crate::moves::Replica,
) {
    for record in desired.drains.values_mut() {
        record
            .forced_stops
            .retain(|stop| stop.app != replica.app || stop.ordinal != replica.ordinal);
    }
}

/// The stops in `record` that still hold a replica: not the ones a
/// scale-down has retired since. A stop whose app is gone, or became a
/// daemon set, is kept as recorded.
fn stops_still_held(
    desired: &crate::council::types::DesiredState,
    record: &DrainRecord,
) -> Vec<ForcedStop> {
    record
        .forced_stops
        .iter()
        .filter(|stop| {
            let replicas = desired
                .apps
                .get(&stop.app)
                .and_then(|spec| declared_replicas(desired, &stop.app, spec));
            replicas.is_none_or(|replicas| {
                held_stops(desired, &stop.app, replicas as usize)
                    .iter()
                    .any(|held| held.ordinal == stop.ordinal)
            })
        })
        .cloned()
        .collect()
}

/// The nodes where a forced drain holds one of `app`'s replicas stopped on
/// the data in its managed volumes (#3367), sorted. The app's homes name
/// such a node too (#3488), but not that a drain holds the replica there.
///
/// A node whose replica a move, a restore or a failover took over isn't one:
/// its copy is an old one, and its stop ended with the handover
/// ([`end_forced_stop`]). One still under way may yet take it: the row's
/// `moving_copies` says so.
pub fn force_stopped_on(
    desired: &crate::council::types::DesiredState,
    app: &AppId,
    spec: &AppSpec,
) -> Vec<String> {
    if !crate::cluster::orchestrate::has_managed_volume(spec) {
        return Vec::new();
    }
    let retired = &desired.security_state.crl.retired_nodes;
    let mut nodes: Vec<String> = desired
        .drains
        .iter()
        .filter(|(node, _)| !retired.contains_key(*node))
        .filter(|(_, record)| {
            record
                .forced_stops
                .iter()
                .any(|stop| &stop.app == app && stop.blocker.leaves_data())
        })
        .map(|(node, _)| node.clone())
        .collect();
    nodes.sort();
    nodes
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    /// #3189 review: a replica runs healthy on an empty volume, so the
    /// warning asks for its data, not its health, before the node is wiped.
    #[test]
    fn a_released_moves_warning_asks_for_the_replicas_data_not_its_health() {
        let released = ReleasedMove {
            app: AppId::new("db", "default"),
            ordinal: 0,
            move_id: crate::moves::MoveId(4),
            tombstones: vec![TombstoneRef {
                node: "node-2".into(),
                path: "/data.move-tombstone-m4-e1".into(),
            }],
        };
        assert_eq!(
            released.warning("node-2"),
            "released default/db replica 0 (move m4): don't wipe node-2 until you've checked \
             db#0 has its data elsewhere; its last good copy was set aside as \
             /data.move-tombstone-m4-e1 on node-2; `relish volumes` lists it if it's still there"
        );
    }

    use super::*;
    use crate::meat::types::{NodeId, Placement};

    fn spec(toml_text: &str) -> AppSpec {
        toml::from_str(toml_text).unwrap()
    }

    /// An app with one volume: managed with no `source`, a host path with.
    fn with_volume(image: &str, source: Option<&str>) -> AppSpec {
        let mut spec = spec(&format!("image = \"{image}\""));
        spec.volumes.push(crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: source.map(Into::into),
            size: None,
            holds_devices: false,
        });
        spec
    }

    fn placed(node: &str, ordinal: u32) -> Placement {
        Placement {
            node_id: NodeId::new(node),
            resources: Default::default(),
            ordinal,
        }
    }

    fn draining(desired: &mut crate::council::types::DesiredState, node: &str, force: bool) {
        desired.drains.insert(
            node.to_string(),
            DrainRecord {
                set_by: "alice".into(),
                owner: DrainOwner::Operator,
                started_at_unix_secs: 100,
                timeout_secs: 60,
                force,
                forced_stops: Vec::new(),
                move_volumes: false,
            },
        );
    }

    fn cold_drain(desired: &mut crate::council::types::DesiredState, node: &str) {
        draining(desired, node, false);
        desired.drains.get_mut(node).unwrap().move_volumes = true;
    }

    fn move_record(
        id: u64,
        phase: crate::moves::MovePhase,
        from: &str,
        to: &str,
    ) -> crate::moves::MoveRecord {
        crate::moves::MoveRecord {
            id: crate::moves::MoveId(id),
            replica: crate::moves::Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            source: NodeId::new(from),
            target: NodeId::new(to),
            mode: crate::moves::MoveMode::Cold,
            epoch: 0,
            spec_fingerprint: "v1".into(),
            phase,
            carries_volumes: true,
            volumes: vec!["/data".into()],
            sized_volumes: false,
            requested_by: format!("drain {from}"),
            cause: crate::moves::MoveCause::Drain { node: from.into() },
            requested_at_unix_ms: 200_000,
            changed_at_unix_ms: 250_000,
            imported_bytes: 0,
            imported_entries: 0,
            transfer: None,
            reason: None,
            stopped_in: None,
            failover: None,
            restore: None,
        }
    }

    /// A cluster with a volume app `db` on `n1`, which is drained with
    /// `--move-volumes`.
    fn volume_app_drained() -> crate::council::types::DesiredState {
        let mut desired = crate::council::types::DesiredState::default();
        let db = AppId::new("db", "default");
        desired.apps.insert(db.clone(), with_volume("db:1", None));
        desired.scheduling.insert(db, vec![placed("n1", 0)]);
        cold_drain(&mut desired, "n1");
        desired
    }

    /// #657 step 4: a drain with `--move-volumes` lists a volume app's
    /// replica as moving cold, with its move once requested, until the move
    /// completes (after activation too, when the replica is placed on the
    /// target); one waiting for recovery keeps the drain from finishing.
    #[test]
    fn a_cold_moving_replica_is_listed_until_its_move_completes() {
        use crate::moves::MovePhase;
        let mut desired = volume_app_drained();
        let quiet = || Some(NodeActivity::default());
        let waiting = status(&desired, "n1", 120, quiet()).unwrap();
        assert!(waiting.blocked.is_empty(), "{waiting:?}");
        assert_eq!(waiting.moving_cold.len(), 1);
        assert_eq!(waiting.moving_cold[0].move_id, None);
        assert_eq!(
            waiting.moving_cold[0].waiting.as_deref(),
            Some("the leader is finding a node to move it to")
        );
        // A refusal the council would give says so (review: not "waiting
        // for a node" when the budget is what holds it).
        let mut spent = desired.clone();
        spent
            .rollouts
            .entry(AppId::new("db", "default"))
            .or_default()
            .relocating
            .push(crate::meat::deploy_types::ReplicaStep {
                ordinal: 9,
                from: "n2".into(),
                holder: crate::meat::deploy_types::StepHolder::Drain,
                unavailable: 1,
                surge: 0,
                granted_at_unix_ms: 1,
            });
        let held = status(&spent, "n1", 120, quiet()).unwrap();
        assert!(
            held.moving_cold[0]
                .waiting
                .as_deref()
                .is_some_and(|why| why.contains("may have 1 down at once")),
            "{held:?}"
        );
        assert_eq!(waiting.phase, DrainPhase::Draining);

        desired.moves.records.insert(
            crate::moves::MoveId(7),
            move_record(7, MovePhase::SourceFenced, "n1", "n2"),
        );
        let moving = status(&desired, "n1", 120, quiet()).unwrap();
        let cold = &moving.moving_cold[0];
        assert_eq!(cold.move_id, Some(crate::moves::MoveId(7)));
        assert_eq!(cold.phase, Some(MovePhase::SourceFenced));
        assert_eq!(cold.target.as_deref(), Some("n2"));
        assert_eq!(cold.since_unix_ms, Some(250_000));

        // Activated: the replica is the target's now, but the drain waits.
        desired
            .scheduling
            .insert(AppId::new("db", "default"), vec![placed("n2", 0)]);
        for (phase, finished) in [
            (MovePhase::Active, false),
            (MovePhase::RecoveryRequired, false),
            // Released: the source's copy is set aside and the replica is
            // ordinary scheduling's, so the node isn't needed for it.
            (MovePhase::Released, true),
            (MovePhase::Completed, true),
        ] {
            desired
                .moves
                .records
                .get_mut(&crate::moves::MoveId(7))
                .unwrap()
                .phase = phase;
            let drain = status(&desired, "n1", 120, quiet()).unwrap();
            assert_eq!(drain.moving_cold.is_empty(), finished, "{phase:?}");
            assert_eq!(drain.phase == DrainPhase::Drained, finished, "{phase:?}");
            // A released move doesn't hold the drain, but the drain says
            // where the replica's last good copy is.
            if phase == MovePhase::Released {
                assert_eq!(
                    drain.released,
                    vec![ReleasedMove {
                        app: AppId::new("db", "default"),
                        ordinal: 0,
                        move_id: crate::moves::MoveId(7),
                        tombstones: vec![TombstoneRef {
                            node: "n1".into(),
                            path: "/data.move-tombstone-m7-e0".into(),
                        }],
                    }]
                );
            } else {
                assert!(drain.released.is_empty(), "{phase:?}");
            }
        }
    }

    /// #657 step 4 review, D1: the drain knows a move off its node by the
    /// move's source, not by comparing clocks. A move an operator asked for
    /// before the drain began, or one stamped by a leader whose clock runs
    /// far behind, still holds the drain until it completes, with or
    /// without `--move-volumes`.
    #[test]
    fn every_activated_move_off_the_node_holds_the_drain_whoever_asked_and_whenever() {
        use crate::moves::MovePhase;
        for move_volumes in [true, false] {
            let mut desired = volume_app_drained();
            desired.drains.get_mut("n1").unwrap().move_volumes = move_volumes;
            desired
                .scheduling
                .insert(AppId::new("db", "default"), vec![placed("n2", 0)]);
            let mut early = move_record(7, MovePhase::Active, "n1", "n2");
            early.requested_by = "alice".into();
            early.cause = crate::moves::MoveCause::Operator;
            early.requested_at_unix_ms = 0;
            desired.moves.records.insert(crate::moves::MoveId(7), early);
            let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
            assert_eq!(drain.moving_cold.len(), 1, "{move_volumes}");
            assert_eq!(
                drain.moving_cold[0].requested_by.as_deref(),
                Some("alice"),
                "who asked shows"
            );
            assert_eq!(
                drain.moving_cold[0].cause,
                Some(crate::moves::MoveCause::Operator),
                "an operator's move, not the drain's"
            );
            assert_eq!(drain.move_volumes, move_volumes);
            assert_eq!(drain.phase, DrainPhase::Draining, "{move_volumes}");
        }
    }

    /// Review D3: a forced drain never stops a replica whose move waits for
    /// recovery: activation put its placement on the target, so it isn't on
    /// the draining node, and `forced_stops` (which reads `live_for`, which
    /// leaves recovery out) never sees it.
    #[test]
    fn a_forced_drain_leaves_a_replica_whose_move_waits_for_recovery() {
        use crate::moves::MovePhase;
        let mut desired = volume_app_drained();
        desired
            .scheduling
            .insert(AppId::new("db", "default"), vec![placed("n2", 0)]);
        desired.moves.records.insert(
            crate::moves::MoveId(7),
            move_record(7, MovePhase::RecoveryRequired, "n1", "n2"),
        );
        assert!(forced_stops(&desired, "n1", DrainOptions { move_volumes: true }).is_empty());
    }

    /// #3457: a volume app stays on a node without a label it requires, so a
    /// drain of that node treats it as any other. It blocks by name, or with
    /// `--move-volumes` goes to a node that has the label. With no such node
    /// it waits, and both the leader's reason and the status name the label.
    #[test]
    fn a_volume_app_whose_node_lacks_its_label_blocks_a_drain_or_moves_to_a_node_that_has_it() {
        let mut desired = volume_app_drained();
        desired
            .apps
            .get_mut(&AppId::new("db", "default"))
            .unwrap()
            .placement = Some(toml::from_str("required = ['disk=ssd']").unwrap());
        let quiet = || Some(NodeActivity::default());
        let cache_of = |nodes: &[(&str, &str)]| {
            let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
            for (name, disk) in nodes {
                let mut state = node(name);
                state.labels = BTreeMap::from([("disk".to_string(), disk.to_string())]).into();
                cache.set_node(state);
            }
            cache
        };
        let plan_with = |cache: &crate::meat::cluster_state::ClusterStateCache| {
            let alive = ["n1", "n2", "n3"].map(NodeId::new).into_iter().collect();
            let transport = crate::moves::VolumeTransport::NodeCertificates;
            cold_move_plan(&desired, cache, &alive, transport, false, 1)
        };

        // n2 comes first by name, and lacks the label as n1 does.
        let plan = plan_with(&cache_of(&[("n1", "hdd"), ("n2", "hdd"), ("n3", "ssd")]));
        let [crate::moves::MoveChange::Request { target, .. }] = plan.requests.as_slice() else {
            panic!("{plan:?}")
        };
        assert_eq!(target.0, "n3");

        let plan = plan_with(&cache_of(&[("n1", "hdd"), ("n2", "hdd")]));
        assert!(plan.requests.is_empty(), "{plan:?}");
        assert!(plan.waiting[0].reason.contains("disk=ssd"), "{plan:?}");
        let drain = status(&desired, "n1", 120, quiet()).unwrap();
        assert_eq!(
            drain.moving_cold[0].no_move_yet(),
            "no move yet: the leader is finding a node to move it to, which has to have disk=ssd"
        );

        desired.drains.get_mut("n1").unwrap().move_volumes = false;
        let drain = status(&desired, "n1", 120, quiet()).unwrap();
        assert_eq!(drain.blocked.len(), 1, "{drain:?}");
        assert_eq!(drain.blocked[0].blocker, Blocker::ManagedVolume);
    }

    /// Without `--move-volumes` the volume app blocks the drain, as before.
    #[test]
    fn without_move_volumes_a_volume_app_still_blocks() {
        let mut desired = volume_app_drained();
        desired.drains.get_mut("n1").unwrap().move_volumes = false;
        let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert!(drain.moving_cold.is_empty());
        assert_eq!(drain.blocked.len(), 1);
    }

    /// A forced drain that moves volumes stops a volume replica in place
    /// unless its move has activated: an activated move is never
    /// interrupted.
    #[test]
    fn a_forced_drain_stops_a_cold_moving_replica_unless_its_move_activated() {
        use crate::moves::MovePhase;
        let mut desired = volume_app_drained();
        let cold = DrainOptions { move_volumes: true };
        desired.moves.records.insert(
            crate::moves::MoveId(7),
            move_record(7, MovePhase::SourceFenced, "n1", "n2"),
        );
        assert_eq!(forced_stops(&desired, "n1", cold).len(), 1);
        desired
            .moves
            .records
            .get_mut(&crate::moves::MoveId(7))
            .unwrap()
            .phase = MovePhase::ActivationAuthorised;
        assert!(forced_stops(&desired, "n1", cold).is_empty());
    }

    fn node(name: &str) -> crate::meat::cluster_state::SchedulerNodeState {
        crate::meat::cluster_state::SchedulerNodeState {
            node_id: NodeId::new(name),
            allocatable: crate::meat::types::Resources::new(8000, 1 << 34, 0),
            allocated: Default::default(),
            labels: std::collections::BTreeMap::new().into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 3600,
            cached_images: Default::default(),
        }
    }

    /// #657 step 4: the leader requests one cold move per volume app for a
    /// drain that moves volumes, to an alive node the scheduler's filter
    /// admits that isn't draining, cordoned or hosting the app, with the
    /// fewest placements; never for a replica a move already holds, and
    /// never again to a node that refused this replica during the drain.
    #[test]
    fn the_leader_requests_a_cold_move_to_the_emptiest_node_that_can_take_it() {
        use crate::moves::{MoveChange, MovePhase, VolumeTransport};
        let mut desired = volume_app_drained();
        // n2 is busy, n3 quiet, n4 cordoned, n5 draining, n6 not alive.
        let web = AppId::new("web", "default");
        desired.apps.insert(web.clone(), spec(r#"image = "web:1""#));
        desired
            .scheduling
            .insert(web, vec![placed("n2", 0), placed("n2", 1)]);
        draining(&mut desired, "n5", false);
        let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
        for name in ["n1", "n2", "n3", "n4", "n5", "n6"] {
            let mut state = node(name);
            state.cordoned = name == "n4";
            cache.set_node(state);
        }
        let alive: std::collections::HashSet<NodeId> = ["n1", "n2", "n3", "n4", "n5"]
            .into_iter()
            .map(NodeId::new)
            .collect();
        let ask = |desired: &crate::council::types::DesiredState| {
            cold_move_requests(
                desired,
                &cache,
                &alive,
                VolumeTransport::NodeCertificates,
                false,
                1,
            )
        };
        let requests = ask(&desired);
        assert_eq!(requests.len(), 1, "{requests:?}");
        let MoveChange::Request {
            target,
            source,
            requested_by,
            ..
        } = &requests[0]
        else {
            panic!("{requests:?}")
        };
        assert_eq!((source.0.as_str(), target.0.as_str()), ("n1", "n3"));
        assert_eq!(requested_by, "drain n1");

        // n3 refused it (the move was cancelled): next is n2.
        let refused = move_record(7, MovePhase::Cancelled, "n1", "n3");
        desired
            .moves
            .records
            .insert(crate::moves::MoveId(7), refused);
        let MoveChange::Request { target, .. } = &ask(&desired)[0] else {
            panic!()
        };
        assert_eq!(target.0, "n2");

        // The one node left refused last time: it's asked again rather than
        // the drain waiting for good.
        let mut only_n3 = desired.clone();
        only_n3.cordons.set(
            "n2",
            crate::cluster::cordon::CordonReason::Operator,
            "alice",
            0,
        );
        let mut cordoned = crate::meat::cluster_state::ClusterStateCache::new();
        for name in ["n1", "n2", "n3"] {
            let mut state = node(name);
            state.cordoned = name == "n2";
            cordoned.set_node(state);
        }
        let again = cold_move_requests(
            &only_n3,
            &cordoned,
            &alive,
            VolumeTransport::NodeCertificates,
            false,
            1,
        );
        let MoveChange::Request { target, .. } = &again[0] else {
            panic!("{again:?}")
        };
        assert_eq!(target.0, "n3");

        // The app's budget is spent by another step (a drain surging
        // another replica, say): the council would refuse the move, so the
        // leader asks nothing, and writes no entry.
        let mut spent = desired.clone();
        spent
            .rollouts
            .entry(AppId::new("db", "default"))
            .or_default()
            .relocating
            .push(crate::meat::deploy_types::ReplicaStep {
                ordinal: 9,
                from: "n2".into(),
                holder: crate::meat::deploy_types::StepHolder::Drain,
                unavailable: 1,
                surge: 0,
                granted_at_unix_ms: 1,
            });
        assert!(ask(&spent).is_empty(), "{:?}", ask(&spent));
        let plan = cold_move_plan(
            &spent,
            &cache,
            &alive,
            VolumeTransport::NodeCertificates,
            false,
            1,
        );
        assert_eq!(plan.waiting.len(), 1, "{plan:?}");
        assert!(
            plan.waiting[0].reason.contains("may have 1 down at once"),
            "{plan:?}"
        );

        // A replica a move holds gets no second one.
        desired.moves.records.insert(
            crate::moves::MoveId(8),
            move_record(8, MovePhase::Prepared, "n1", "n2"),
        );
        assert!(ask(&desired).is_empty());
    }

    /// #3488: n3 holds the volume of a replica that hasn't come back to it
    /// yet, so the drain moves n1's replica to busier n2 instead: on n3 the
    /// two would share, or overwrite, one volume.
    #[test]
    fn a_cold_move_never_targets_a_home_that_waits_for_its_own_replica() {
        use crate::moves::{MoveChange, VolumeTransport};
        let mut desired = volume_app_drained();
        let db = AppId::new("db", "default");
        desired.apps.get_mut(&db).unwrap().replicas = Replicas::Fixed(2);
        desired
            .last_placed_nodes
            .insert(db, [(0, NodeId::new("n1")), (1, NodeId::new("n3"))].into());
        let web = AppId::new("web", "default");
        desired.apps.insert(web.clone(), spec(r#"image = "web:1""#));
        desired.scheduling.insert(web, vec![placed("n2", 0)]);
        let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
        for name in ["n1", "n2", "n3"] {
            cache.set_node(node(name));
        }
        let alive = ["n1", "n2", "n3"].map(NodeId::new).into();
        let transport = VolumeTransport::NodeCertificates;
        let requests = cold_move_requests(&desired, &cache, &alive, transport, false, 1);
        let [MoveChange::Request { target, .. }] = requests.as_slice() else {
            panic!("{requests:?}")
        };
        assert_eq!(target.0, "n2");
    }

    /// #659: each request comes with the choice behind its target, and a
    /// replica that waits comes with why, for the timeline's
    /// `placement.move_target` and `placement.move_no_target` decisions.
    #[test]
    fn a_cold_move_plan_says_why_its_target_and_why_a_replica_waits() {
        use crate::moves::{MovePhase, Replica, VolumeTransport};
        let mut desired = volume_app_drained();
        let web = AppId::new("web", "default");
        desired.apps.insert(web.clone(), spec(r#"image = "web:1""#));
        desired
            .scheduling
            .insert(web, vec![placed("n2", 0), placed("n2", 1)]);
        draining(&mut desired, "n5", false);
        // n2 is busy, n3 quiet, n4 cordoned, n5 draining, n6 not alive.
        let cache_with = |cordoned: &[&str]| {
            let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
            for name in ["n1", "n2", "n3", "n4", "n5", "n6"] {
                let mut state = node(name);
                state.cordoned = cordoned.contains(&name);
                cache.set_node(state);
            }
            cache
        };
        let alive: std::collections::HashSet<NodeId> = ["n1", "n2", "n3", "n4", "n5"]
            .into_iter()
            .map(NodeId::new)
            .collect();
        let plan = |desired: &crate::council::types::DesiredState, cordoned: &[&str]| {
            cold_move_plan(
                desired,
                &cache_with(cordoned),
                &alive,
                VolumeTransport::NodeCertificates,
                false,
                1,
            )
        };
        let db = Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        };

        let chosen = plan(&desired, &["n4"]);
        assert_eq!(chosen.requests.len(), 1, "{chosen:?}");
        assert!(chosen.waiting.is_empty(), "{chosen:?}");
        assert_eq!(
            chosen.choices,
            [TargetChoice {
                draining: "n1".into(),
                replica: db.clone(),
                target: NodeId::new("n3"),
                placements: 0,
                admissible: 2,
                runner_up: Some(NodeId::new("n2")),
                sat_out: Vec::new(),
            }]
        );

        // The replica's last move was cancelled to n3, which sits out: n2
        // is the only node chosen among, and the choice says who sat out.
        let refused = move_record(7, MovePhase::Cancelled, "n1", "n3");
        desired
            .moves
            .records
            .insert(crate::moves::MoveId(7), refused);
        let chosen = plan(&desired, &["n4"]);
        assert_eq!(
            chosen.choices,
            [TargetChoice {
                draining: "n1".into(),
                replica: db.clone(),
                target: NodeId::new("n2"),
                placements: 2,
                admissible: 1,
                runner_up: None,
                sat_out: vec![NodeId::new("n3")],
            }]
        );

        // With n2 cordoned n3 is the only node left, and is asked again:
        // nobody sat out.
        let chosen = plan(&desired, &["n2", "n4"]);
        assert_eq!(chosen.choices.len(), 1, "{chosen:?}");
        let choice = &chosen.choices[0];
        assert_eq!(
            (choice.target.0.as_str(), choice.admissible),
            ("n3", 1),
            "{choice:?}"
        );
        assert!(choice.sat_out.is_empty() && choice.runner_up.is_none());

        // With n3 cordoned too no node is left: the replica waits, with no
        // target, and the reason is the plan's own.
        let none = plan(&desired, &["n2", "n3", "n4"]);
        assert!(none.requests.is_empty() && none.choices.is_empty());
        assert_eq!(none.waiting.len(), 1, "{none:?}");
        let wait = &none.waiting[0];
        assert_eq!(
            (wait.draining.as_str(), &wait.replica, &wait.target),
            ("n1", &db, &None)
        );
        assert!(wait.reason.starts_with("no node can take it"), "{wait:?}");

        // The app's budget is spent by another step: a node could take the
        // replica, the council would refuse the move, and the wait names
        // the node and carries the council's words. No choice is recorded
        // for a move that isn't requested.
        desired
            .rollouts
            .entry(AppId::new("db", "default"))
            .or_default()
            .relocating
            .push(crate::meat::deploy_types::ReplicaStep {
                ordinal: 9,
                from: "n2".into(),
                holder: crate::meat::deploy_types::StepHolder::Drain,
                unavailable: 1,
                surge: 0,
                granted_at_unix_ms: 1,
            });
        let spent = plan(&desired, &["n4"]);
        assert!(spent.requests.is_empty() && spent.choices.is_empty());
        assert_eq!(spent.waiting.len(), 1, "{spent:?}");
        let wait = &spent.waiting[0];
        assert_eq!(wait.target, Some(NodeId::new("n2")));
        assert!(wait.reason.contains("may have 1 down at once"), "{wait:?}");
    }

    /// #657 step 4 with #3099's fit check: a target that can't run the
    /// replica would end the move `recovery-required`, which needs an
    /// operator, so the leader judges each target as the scheduler does,
    /// with every committed placement and every move moving in reserved.
    /// A full node is skipped for the next; with none left the replica
    /// waits, naming why.
    #[test]
    fn a_drain_skips_a_full_target_and_waits_when_no_node_fits() {
        use crate::moves::{MoveChange, VolumeTransport};
        let mut desired = volume_app_drained();
        let db = AppId::new("db", "default");
        desired.apps.get_mut(&db).unwrap().cpu = Some(crate::config::types::ResourceRange {
            request: 3000,
            limit: 3000,
        });
        // n2 is the emptiest but has only 2000m left once its committed
        // placement is reserved; n3 has room.
        let busy = AppId::new("busy", "default");
        let mut busy_spec = spec(r#"image = "busy:1""#);
        busy_spec.cpu = Some(crate::config::types::ResourceRange {
            request: 6000,
            limit: 6000,
        });
        desired.apps.insert(busy.clone(), busy_spec);
        let mut busy_placement = placed("n2", 0);
        busy_placement.resources = crate::meat::types::Resources::new(6000, 0, 0);
        desired.scheduling.insert(busy, vec![busy_placement]);
        let filler = AppId::new("filler", "default");
        desired
            .apps
            .insert(filler.clone(), spec(r#"image = "filler:1""#));
        desired
            .scheduling
            .insert(filler, vec![placed("n3", 0), placed("n3", 1)]);
        let cache_of = |names: &[&str]| {
            let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
            for name in names {
                cache.set_node(node(name));
            }
            cache
        };
        let alive: std::collections::HashSet<NodeId> =
            ["n1", "n2", "n3"].into_iter().map(NodeId::new).collect();
        let plan_with = |cache: &crate::meat::cluster_state::ClusterStateCache| {
            cold_move_plan(
                &desired,
                cache,
                &alive,
                VolumeTransport::NodeCertificates,
                false,
                1,
            )
        };

        let plan = plan_with(&cache_of(&["n1", "n2", "n3"]));
        let [MoveChange::Request { target, .. }] = plan.requests.as_slice() else {
            panic!("{plan:?}")
        };
        assert_eq!(target.0, "n3", "the full n2 is skipped");

        // n2 is the only other node: the replica waits, and no move is
        // requested to end `recovery-required`.
        let plan = plan_with(&cache_of(&["n1", "n2"]));
        assert!(plan.requests.is_empty(), "{plan:?}");
        assert_eq!(plan.waiting.len(), 1, "{plan:?}");
        let reason = &plan.waiting[0].reason;
        assert!(
            reason.starts_with("no node can take it: node n2 can't take a replica of")
                && reason.contains("one replica requests cpu=3000m"),
            "{reason}"
        );
    }

    /// #657 step 4: with `--move-volumes` a volume app moves cold; a host
    /// path still blocks, even beside a managed volume; nothing else
    /// changes.
    #[test]
    fn a_drain_that_moves_volumes_moves_a_volume_app_cold_and_still_blocks_a_host_path() {
        let cold = DrainOptions { move_volumes: true };
        assert_eq!(
            classify(&with_volume("db:1", None), cold),
            AppDrain::ColdMoves
        );
        assert_eq!(
            classify(&with_volume("cache:1", Some("/srv/cache")), cold),
            AppDrain::Blocked(Blocker::HostPath)
        );
        let mut both = with_volume("db:1", None);
        both.volumes.push(crate::config::types::VolumeSpec {
            path: "/srv".into(),
            source: Some("/srv/cache".into()),
            size: None,
            holds_devices: false,
        });
        assert_eq!(classify(&both, cold), AppDrain::Blocked(Blocker::HostPath));
        assert_eq!(classify(&spec(r#"image = "web:1""#), cold), AppDrain::Moves);
        assert!(surges(&spec(r#"image = "web:1""#)));
        assert!(!surges(&with_volume("db:1", None)));
    }

    #[test]
    fn a_stateless_app_moves_a_volume_app_blocks_and_a_daemon_stays() {
        assert_eq!(
            classify(&spec(r#"image = "web:1""#), DrainOptions::default()),
            AppDrain::Moves
        );
        assert_eq!(
            classify(&with_volume("db:1", None), DrainOptions::default()),
            AppDrain::Blocked(Blocker::ManagedVolume)
        );
        assert_eq!(
            classify(
                &with_volume("cache:1", Some("/srv/cache")),
                DrainOptions::default()
            ),
            AppDrain::Blocked(Blocker::HostPath)
        );
        assert_eq!(
            classify(
                &spec("image = \"ship:1\"\nreplicas = \"*\"\n"),
                DrainOptions::default()
            ),
            AppDrain::Stays
        );
    }

    #[test]
    fn the_old_replica_stays_until_its_replacement_serves() {
        let leaving = [Leaving {
            ordinal: 0,
            serving: true,
        }];
        // Three replicas, budget three: two others serve, the replacement
        // is still starting.
        assert!(releasable(&leaving, 2, 3, 0).is_empty());
        // The replacement serves.
        assert_eq!(releasable(&leaving, 3, 3, 0), BTreeSet::from([0]));
    }

    #[test]
    fn a_replica_that_serves_nothing_stops_at_once() {
        let leaving = [Leaving {
            ordinal: 4,
            serving: false,
        }];
        assert_eq!(releasable(&leaving, 0, 3, 0), BTreeSet::from([4]));
    }

    #[test]
    fn a_replica_with_no_replacement_stays_whatever_the_budget() {
        let leaving = [
            Leaving {
                ordinal: 0,
                serving: true,
            },
            Leaving {
                ordinal: 1,
                serving: false,
            },
        ];
        assert_eq!(releasable(&leaving, 5, 0, 1), BTreeSet::from([1]));
        assert!(releasable(&leaving, 5, 0, 2).is_empty());
    }

    #[test]
    fn max_unavailable_lets_a_replica_stop_before_its_replacement_serves() {
        let leaving = [
            Leaving {
                ordinal: 0,
                serving: true,
            },
            Leaving {
                ordinal: 1,
                serving: true,
            },
        ];
        // Four replicas, two here, max_unavailable = 1: one may stop now.
        assert_eq!(releasable(&leaving, 2, 3, 0), BTreeSet::from([1]));
    }

    /// Review of #3196: the status carries how the owning rollout holds
    /// the node, from the council's rollout record, and only that
    /// rollout's.
    #[test]
    fn a_rollouts_drain_says_how_the_rollout_holds_the_node() {
        use crate::os::rollout::{OsNodePhase, OsRolloutPhase, RolloutHold};
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let hold = |desired: &crate::council::types::DesiredState| {
            status(desired, "n1", 0, Some(NodeActivity::default()))
                .unwrap()
                .rollout_hold
        };
        let mut rollout = crate::os::rollout::plan(
            "os-1",
            "2026.42.0",
            "u",
            "n3",
            vec![("n1".into(), "n1".into(), false, "2026.41.0".into())],
            0,
        );
        rollout.nodes[0].phase = OsNodePhase::Draining;
        desired.os_rollout = Some(rollout);
        assert_eq!(hold(&desired), None, "an operator's drain");
        assert!(
            serde_json::to_value(status(&desired, "n1", 0, None).unwrap())
                .unwrap()
                .get("rollout_hold")
                .is_none(),
            "left out of an operator's JSON"
        );

        desired.drains.get_mut("n1").unwrap().owner = DrainOwner::OsRollout {
            rollout_id: "os-1".into(),
        };
        assert_eq!(hold(&desired), Some(RolloutHold::Draining { waits: true }));
        let json = serde_json::to_value(status(&desired, "n1", 0, None).unwrap()).unwrap();
        assert_eq!(json["rollout_hold"]["state"], "draining");
        assert_eq!(json["rollout_hold"]["waits"], true);

        let rollout = desired.os_rollout.as_mut().unwrap();
        rollout.nodes[0].phase = OsNodePhase::DrainStalled { reason: "x".into() };
        rollout.phase = OsRolloutPhase::Paused { reason: "x".into() };
        assert_eq!(hold(&desired), Some(RolloutHold::Stalled));

        // Another run's record isn't this drain's rollout.
        desired.os_rollout.as_mut().unwrap().rollout_id = "os-1-retry".into();
        assert_eq!(hold(&desired), None);
        desired.os_rollout = None;
        assert_eq!(hold(&desired), None);
    }

    /// #3120's `wtf` tells an OS rollout's drain from an operator's, so
    /// every status read carries whose drain it is, and the JSON says so.
    #[test]
    fn the_status_says_whose_drain_it_is() {
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let read = status(&desired, "n1", 0, Some(NodeActivity::default())).unwrap();
        assert_eq!(read.owner, DrainOwner::Operator);
        assert_eq!(
            serde_json::to_value(&read).unwrap()["owner"]["kind"],
            "operator"
        );

        desired.drains.get_mut("n1").unwrap().owner = DrainOwner::OsRollout {
            rollout_id: "os-1".into(),
        };
        let read = status(&desired, "n1", 0, Some(NodeActivity::default())).unwrap();
        assert_eq!(
            read.owner,
            DrainOwner::OsRollout {
                rollout_id: "os-1".into()
            }
        );
        let json = serde_json::to_value(&read).unwrap();
        assert_eq!(json["owner"]["kind"], "os_rollout");
        assert_eq!(json["owner"]["rollout_id"], "os-1");
    }

    /// A stateless app pinned to a label only the draining node has, as the
    /// scheduler's pass leaves it: both replicas kept where they are, and
    /// the app recorded as short.
    fn pinned_to_n1(placed_elsewhere: u32) -> crate::council::types::DesiredState {
        let mut desired = crate::council::types::DesiredState::default();
        let app = AppId::new("web", "default");
        desired.apps.insert(
            app.clone(),
            spec("image = \"web:1\"\nreplicas = 2\n[placement]\nrequired = [\"x=yes\"]\n"),
        );
        desired
            .scheduling
            .insert(app.clone(), vec![placed("n1", 0), placed("n1", 1)]);
        draining(&mut desired, "n1", false);
        desired.unschedulable.insert(
            app,
            crate::meat::types::Unschedulable {
                placed: placed_elsewhere,
                wanted: 2,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch,
            },
        );
        desired
    }

    /// #3218: a replica whose replacement no node can take isn't moving,
    /// whatever the drain's status used to say. It waits, and says why in
    /// the scheduler's own words, with the labels it looked for.
    #[test]
    fn a_replica_no_other_node_can_take_is_waiting_not_moving() {
        let desired = pinned_to_n1(0);
        let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert!(drain.moving.is_empty(), "{:?}", drain.moving);
        let waiting: Vec<u32> = drain.waiting.iter().map(|wait| wait.ordinal).collect();
        assert_eq!(waiting, [0, 1]);
        assert_eq!(
            drain.waiting[0].to_string(),
            "no node can take a replacement: no ready node has its required labels (x=yes)"
        );
        assert_eq!(
            drain.phase,
            DrainPhase::Draining,
            "it still holds the drain"
        );
        assert!(drain.has_work_left());
    }

    /// #3218: only as many replicas wait as the app is short of. The
    /// scheduler keeps the lowest ordinals where they are, so those are the
    /// ones that wait; the rest have a replacement on its way.
    #[test]
    fn only_as_many_replicas_wait_as_the_app_is_short() {
        let desired = pinned_to_n1(1);
        let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        let waiting: Vec<u32> = drain.waiting.iter().map(|wait| wait.ordinal).collect();
        let moving: Vec<u32> = drain.moving.iter().map(|moving| moving.ordinal).collect();
        assert_eq!((waiting, moving), (vec![0], vec![1]));
    }

    /// #3218: an app that's short while none of its replicas is on the
    /// draining node makes nothing wait there, and one the scheduler places
    /// in full is moving, as before.
    #[test]
    fn a_replica_with_a_replacement_to_come_is_still_moving() {
        let mut desired = pinned_to_n1(0);
        desired.unschedulable.clear();
        let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert!(drain.waiting.is_empty());
        assert_eq!(drain.moving.len(), 2);
    }

    /// #3227: `web` wants three replicas and had two on `n1`, which is
    /// draining. One replacement found a node (`web-3` on `n3`) and the
    /// other didn't, so the app is recorded one short. `api` is part-way
    /// through an ordinary move off `n1`.
    fn one_stranded_on_n1() -> crate::council::types::DesiredState {
        let mut desired = crate::council::types::DesiredState::default();
        let web = AppId::new("web", "default");
        desired
            .apps
            .insert(web.clone(), spec("image = \"web:1\"\nreplicas = 3\n"));
        desired.scheduling.insert(
            web.clone(),
            vec![
                placed("n1", 0),
                placed("n1", 1),
                placed("n2", 2),
                placed("n3", 3),
            ],
        );
        let api = AppId::new("api", "default");
        desired.apps.insert(api.clone(), spec(r#"image = "api:1""#));
        desired
            .scheduling
            .insert(api, vec![placed("n1", 0), placed("n2", 1)]);
        draining(&mut desired, "n1", false);
        desired.unschedulable.insert(
            web,
            crate::meat::types::Unschedulable {
                placed: 2,
                wanted: 3,
                reason: crate::meat::types::UnplacedReason::NoRoom,
            },
        );
        desired
    }

    /// The stop a forced drain records for `web-0`, which no node can take.
    fn web_0_stopped() -> ForcedStop {
        ForcedStop {
            app: AppId::new("web", "default"),
            ordinal: 0,
            blocker: Blocker::NoNode,
            reason: Some(crate::meat::types::UnplacedReason::NoRoom),
            replicas_at_stop: 3,
        }
    }

    /// #3227: a forced drain stops exactly the replicas that wait for a
    /// node no other node can be, with the scheduler's reason. A replica
    /// whose replacement found a node isn't among them, nor is an app that
    /// is simply moving: those still move.
    #[test]
    fn a_forced_drain_stops_exactly_the_replicas_no_node_can_take() {
        let desired = one_stranded_on_n1();
        let waiting = status(&desired, "n1", 120, Some(NodeActivity::default()))
            .unwrap()
            .waiting;
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(
            forced_stops(&desired, "n1", DrainOptions::default()),
            vec![web_0_stopped()]
        );
        assert_eq!(
            web_0_stopped().why(),
            "had no other node that could take it (no node that can run it has room)"
        );
        assert!(web_0_stopped().runs_short());
    }

    /// #3227: the app runs short by exactly the replicas the forced drain
    /// stopped for want of a node, and no other app's count changes.
    #[test]
    fn an_app_runs_short_by_exactly_its_stranded_replicas() {
        let mut desired = one_stranded_on_n1();
        let web = AppId::new("web", "default");
        let api = AppId::new("api", "default");
        let count = |desired: &crate::council::types::DesiredState, app: &AppId| {
            wanted_replicas(desired, app, &desired.apps[app])
        };
        assert_eq!(count(&desired, &web), Some(3));
        let stops = forced_stops(&desired, "n1", DrainOptions::default());
        desired.drains.get_mut("n1").unwrap().forced_stops = stops;
        assert_eq!(count(&desired, &web), Some(2));
        assert_eq!(count(&desired, &api), Some(1));
    }

    /// One of `app`'s replicas, on n1, stopped by a forced drain when the
    /// app wanted `replicas_at_stop`.
    fn stop_one(
        desired: &mut crate::council::types::DesiredState,
        app: &AppId,
        ordinal: u32,
        blocker: Blocker,
        replicas_at_stop: u32,
    ) {
        desired
            .drains
            .get_mut("n1")
            .unwrap()
            .forced_stops
            .push(ForcedStop {
                app: app.clone(),
                ordinal,
                blocker,
                reason: (blocker == Blocker::NoNode)
                    .then_some(crate::meat::types::UnplacedReason::NoRoom),
                replicas_at_stop,
            });
    }

    /// Review of #3227: a scale-down while a forced drain holds a replica
    /// stopped retires the stopped replica, never a running one. An app of
    /// two with web-0 stopped and web-1 serving, scaled to one, still wants
    /// its one: before, it wanted 1 - 1 = 0 and the pass stopped web-1.
    #[test]
    fn a_scale_down_retires_the_stopped_replica_before_a_running_one() {
        let web = AppId::new("web", "default");
        let wanted = |replicas: u32, stops: &[u32], at_stop: u32| {
            let mut desired = crate::council::types::DesiredState::default();
            desired.apps.insert(
                web.clone(),
                spec(&format!("image = \"web:1\"\nreplicas = {replicas}\n")),
            );
            draining(&mut desired, "n1", true);
            for ordinal in stops {
                stop_one(&mut desired, &web, *ordinal, Blocker::NoNode, at_stop);
            }
            wanted_replicas(&desired, &web, &desired.apps[&web])
        };
        // Stopped at two, still two: one short, as approved.
        assert_eq!(wanted(2, &[0], 2), Some(1));
        // Scaled down to one: the stopped replica is the one retired.
        assert_eq!(wanted(1, &[0], 2), Some(1));
        // Three with one stopped, down to two: both running ones stay.
        assert_eq!(wanted(2, &[0], 3), Some(2));
        // Scaled up to four: still one short.
        assert_eq!(wanted(4, &[0], 2), Some(3));
        // Two of four stopped, down to three: one retired, one still held.
        assert_eq!(wanted(3, &[0, 1], 4), Some(2));
    }

    /// The same through the autoscaler's override, which is how most
    /// scale-downs arrive, and for a volume app, whose stopped replica
    /// leaves its data on the node.
    #[test]
    fn an_autoscaled_or_volume_app_keeps_its_running_replica_on_a_scale_down() {
        let web = AppId::new("web", "default");
        let mut desired = crate::council::types::DesiredState::default();
        desired
            .apps
            .insert(web.clone(), spec("image = \"web:1\"\nreplicas = 2\n"));
        draining(&mut desired, "n1", true);
        stop_one(&mut desired, &web, 0, Blocker::NoNode, 2);
        desired.autoscale_overrides.push((web.to_string(), 1));
        assert_eq!(
            wanted_replicas(&desired, &web, &desired.apps[&web]),
            Some(1)
        );

        let db = AppId::new("db", "default");
        let mut volume = with_volume("db:1", None);
        volume.replicas = Replicas::Fixed(1);
        desired.apps.insert(db.clone(), volume);
        stop_one(&mut desired, &db, 0, Blocker::ManagedVolume, 2);
        assert_eq!(wanted_replicas(&desired, &db, &desired.apps[&db]), Some(1));
    }

    /// A stop a scale-down retired isn't reported as stopped: the replica
    /// no longer exists, and the app isn't short of it.
    #[test]
    fn a_retired_stop_is_not_listed_as_stopped() {
        let web = AppId::new("web", "default");
        let mut desired = crate::council::types::DesiredState::default();
        desired
            .apps
            .insert(web.clone(), spec("image = \"web:1\"\nreplicas = 2\n"));
        desired
            .scheduling
            .insert(web.clone(), vec![placed("n2", 1)]);
        draining(&mut desired, "n1", true);
        stop_one(&mut desired, &web, 0, Blocker::NoNode, 2);
        let listed = |desired: &crate::council::types::DesiredState| {
            status(desired, "n1", 110, Some(NodeActivity::default()))
                .unwrap()
                .stopped
                .len()
        };
        assert_eq!(listed(&desired), 1);
        desired.apps.get_mut(&web).unwrap().replicas = Replicas::Fixed(1);
        assert_eq!(listed(&desired), 0);
    }

    /// Review of #3227, second round: a scale-down bigger than the number
    /// of stops mustn't leave credit that cancels a later stop. Five
    /// wanted, one stopped, scaled to two (the stop is retired, two run),
    /// then another stopped: it wants one, not two.
    #[test]
    fn a_stop_after_a_large_scale_down_still_counts() {
        let web = AppId::new("web", "default");
        let mut desired = crate::council::types::DesiredState::default();
        let set = |desired: &mut crate::council::types::DesiredState, replicas: u32| {
            desired.apps.insert(
                web.clone(),
                spec(&format!("image = \"web:1\"\nreplicas = {replicas}\n")),
            );
            settle_forced_stops(desired);
        };
        let wanted = |desired: &crate::council::types::DesiredState| {
            wanted_replicas(desired, &web, &desired.apps[&web])
        };
        set(&mut desired, 5);
        draining(&mut desired, "n1", true);
        stop_one(&mut desired, &web, 0, Blocker::NoNode, 5);
        settle_forced_stops(&mut desired);
        assert_eq!(wanted(&desired), Some(4));
        set(&mut desired, 2);
        assert_eq!(wanted(&desired), Some(2));
        assert!(desired.drains["n1"].forced_stops.is_empty(), "retired");
        stop_one(&mut desired, &web, 1, Blocker::NoNode, 2);
        settle_forced_stops(&mut desired);
        assert_eq!(wanted(&desired), Some(1));

        // A stop retired once stays retired: down and up again runs all.
        set(&mut desired, 1);
        set(&mut desired, 4);
        assert_eq!(wanted(&desired), Some(4));

        // Stops on two drains settle together and share one count.
        draining(&mut desired, "n2", true);
        stop_one(&mut desired, &web, 2, Blocker::NoNode, 4);
        settle_forced_stops(&mut desired);
        desired
            .drains
            .get_mut("n2")
            .unwrap()
            .forced_stops
            .push(ForcedStop {
                app: web.clone(),
                ordinal: 3,
                blocker: Blocker::NoNode,
                reason: Some(crate::meat::types::UnplacedReason::NoRoom),
                replicas_at_stop: 4,
            });
        settle_forced_stops(&mut desired);
        assert_eq!(wanted(&desired), Some(2));
        set(&mut desired, 3);
        assert_eq!(wanted(&desired), Some(2), "one retired, one held");
        let left: Vec<(u32, u32)> = desired
            .drains
            .values()
            .flat_map(|record| &record.forced_stops)
            .map(|stop| (stop.ordinal, stop.replicas_at_stop))
            .collect();
        assert_eq!(left, [(2, 3)], "the highest ordinal went");
    }

    /// `relish stop` isn't a scale-down: the app's count is what it was, so
    /// its forced stops are kept, and starting it again leaves the stopped
    /// replica stopped until the uncordon. A volume replica started
    /// elsewhere would come up on an empty volume. A spec can't ask for
    /// zero replicas, so this is the only way to zero.
    #[test]
    fn stopping_an_app_and_starting_it_again_keeps_its_forced_stops() {
        let web = AppId::new("web", "default");
        let mut desired = crate::council::types::DesiredState::default();
        desired
            .apps
            .insert(web.clone(), spec("image = \"web:1\"\nreplicas = 2\n"));
        draining(&mut desired, "n1", true);
        stop_one(&mut desired, &web, 0, Blocker::NoNode, 2);
        desired.stopped_apps.insert(web.clone());
        settle_forced_stops(&mut desired);
        assert_eq!(
            wanted_replicas(&desired, &web, &desired.apps[&web]),
            Some(0)
        );
        assert_eq!(desired.drains["n1"].forced_stops.len(), 1);
        desired.stopped_apps.remove(&web);
        settle_forced_stops(&mut desired);
        assert_eq!(
            wanted_replicas(&desired, &web, &desired.apps[&web]),
            Some(1)
        );
    }

    /// One step of an app's life under forced drains.
    #[derive(Debug, Clone)]
    enum Step {
        /// The app is scaled to this count.
        Scale(u32),
        /// A forced drain stops one more replica, if one is running.
        Stop,
    }

    proptest! {
        /// Random stops and scale changes, checked after every step
        /// against the rule in words: a stop holds one more replica, a
        /// scale-down takes from the held stops first, and a scale-up
        /// leaves them alone.
        #[test]
        fn stops_and_scale_changes_in_any_order_follow_the_rule(
            start in 1u32..8,
            steps in proptest::collection::vec(
                prop_oneof![(1u32..9).prop_map(Step::Scale), Just(Step::Stop)],
                0..24,
            ),
        ) {
            let web = AppId::new("web", "default");
            let mut desired = crate::council::types::DesiredState::default();
            let set = |desired: &mut crate::council::types::DesiredState, replicas: u32| {
                desired.apps.insert(
                    web.clone(),
                    spec(&format!("image = \"web:1\"\nreplicas = {replicas}\n")),
                );
            };
            set(&mut desired, start);
            draining(&mut desired, "n1", true);
            let (mut count, mut held, mut next_ordinal) = (start, 0u32, 0u32);
            for step in steps {
                match step {
                    Step::Scale(to) => {
                        held = held.saturating_sub(count.saturating_sub(to));
                        count = to;
                        set(&mut desired, to);
                    }
                    Step::Stop if held < count => {
                        held += 1;
                        stop_one(&mut desired, &web, next_ordinal, Blocker::NoNode, count);
                        next_ordinal += 1;
                    }
                    Step::Stop => {}
                }
                settle_forced_stops(&mut desired);
                let wanted = wanted_replicas(&desired, &web, &desired.apps[&web]);
                prop_assert_eq!(wanted, Some((count - held) as usize), "after {:?}", step);
                let listed = status(&desired, "n1", 110, Some(NodeActivity::default()))
                    .unwrap()
                    .stopped
                    .len();
                prop_assert_eq!(listed, held as usize);
            }
        }
    }

    proptest! {
        /// Whatever the counts: an app never runs more than it asks for,
        /// a scale-up runs short by exactly what's stopped, and a
        /// scale-down alone never takes an app that had a running replica
        /// to none.
        #[test]
        fn a_scale_down_alone_never_leaves_an_app_with_no_replica(
            at_stop in 1usize..12,
            stopped in 0usize..12,
            replicas in 0usize..16,
        ) {
            let stopped = stopped.min(at_stop);
            let held = still_held(stopped, at_stop, replicas);
            prop_assert!(held <= replicas.min(stopped));
            let want = replicas - held;
            if replicas >= at_stop {
                prop_assert_eq!(want, replicas - stopped);
            }
            // Some replica was running at the stop, and the app still asks
            // for one: it keeps one.
            if stopped < at_stop && replicas >= 1 {
                prop_assert!(want >= 1, "wants {want} of {replicas}");
            }
            // It never runs more than were running at the stop, unless it
            // was scaled up.
            if replicas <= at_stop {
                prop_assert!(want <= at_stop - stopped);
            }
        }
    }

    /// #3227: a replica stopped for want of a node is stopping while it's
    /// still placed, never waiting or moving, and the app's other replica
    /// on the node still moves. The council's record of the app being
    /// short is a pass old by then: it mustn't make the other replica
    /// wait, or let a second `--force` stop it too.
    #[test]
    fn a_stranded_replica_a_forced_drain_stopped_is_stopping_then_stopped() {
        let mut desired = one_stranded_on_n1();
        let stops = forced_stops(&desired, "n1", DrainOptions::default());
        let record = desired.drains.get_mut("n1").unwrap();
        record.force = true;
        record.forced_stops = stops;
        let web_0 = DrainWorkload {
            app: AppId::new("web", "default"),
            ordinal: 0,
        };

        let first = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert_eq!(first.stopping, vec![web_0.clone()]);
        assert!(first.waiting.is_empty(), "{:?}", first.waiting);
        let moving: Vec<(&str, u32)> = first
            .moving
            .iter()
            .map(|moving| (moving.app.name.as_str(), moving.ordinal))
            .collect();
        assert_eq!(moving, [("api", 0), ("web", 1)]);
        assert_eq!(first.stopped, vec![web_0_stopped()]);
        assert_eq!(first.phase, DrainPhase::Draining);
        let json = serde_json::to_value(&first).unwrap();
        assert_eq!(json["stopped"][0]["blocker"], "no_node");
        assert_eq!(json["stopped"][0]["reason"], "no_room");

        // Forced again before the scheduler's next pass: nothing new.
        assert!(forced_stops(&desired, "n1", DrainOptions::default()).is_empty());

        // The pass dropped it, and the moves finished.
        desired.scheduling.insert(
            AppId::new("web", "default"),
            vec![placed("n2", 2), placed("n3", 3)],
        );
        desired
            .scheduling
            .insert(AppId::new("api", "default"), vec![placed("n2", 1)]);
        desired.unschedulable.clear();
        let done = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
        assert_eq!(done.stopped, vec![web_0_stopped()]);
    }

    /// #3227: `--force` stops what waits when it's applied. On a node that
    /// isn't draining yet nothing waits, whatever the app's record says,
    /// so the first forced drain stops no such replica.
    #[test]
    fn a_forced_drain_of_a_node_not_yet_draining_stops_no_waiting_replica() {
        let mut desired = one_stranded_on_n1();
        desired.drains.clear();
        assert!(forced_stops(&desired, "n1", DrainOptions::default()).is_empty());
    }

    /// #3218, the review of #3236: an app with a replica on each of two
    /// draining nodes, short by one. Both statuses read the same shortfall,
    /// so exactly one replica waits across the two, the lowest ordinal.
    #[test]
    fn an_app_on_two_draining_nodes_waits_once_across_them() {
        let mut desired = pinned_to_n1(1);
        let app = AppId::new("web", "default");
        desired
            .scheduling
            .insert(app, vec![placed("n1", 0), placed("n2", 1)]);
        draining(&mut desired, "n2", false);
        let lists = |node: &str| {
            let drain = status(&desired, node, 120, Some(NodeActivity::default())).unwrap();
            let ordinals = |list: Vec<u32>| list;
            (
                ordinals(drain.waiting.iter().map(|w| w.ordinal).collect()),
                ordinals(drain.moving.iter().map(|m| m.ordinal).collect()),
            )
        };
        assert_eq!(lists("n1"), (vec![0], vec![]));
        assert_eq!(lists("n2"), (vec![], vec![1]));
    }

    /// #3218, the review of #3236: only a replica the drain would move can
    /// wait. A volume app is blocked and a daemon's copy stays, short or
    /// not.
    #[test]
    fn a_volume_app_and_a_daemon_copy_never_wait() {
        let mut desired = crate::council::types::DesiredState::default();
        for (name, app_spec) in [
            ("db", with_volume("db:1", None)),
            ("ship", spec("image = \"ship:1\"\nreplicas = \"*\"\n")),
        ] {
            let app = AppId::new(name, "default");
            desired.apps.insert(app.clone(), app_spec);
            desired
                .scheduling
                .insert(app.clone(), vec![placed("n1", 0)]);
            desired.unschedulable.insert(
                app,
                crate::meat::types::Unschedulable {
                    placed: 0,
                    wanted: 1,
                    reason: crate::meat::types::UnplacedReason::NoRoom,
                },
            );
        }
        draining(&mut desired, "n1", false);
        let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert!(drain.waiting.is_empty(), "{:?}", drain.waiting);
        assert_eq!(drain.blocked.len(), 1);
        assert_eq!(drain.stays.len(), 1);
    }

    #[test]
    fn status_sorts_the_node_into_moving_blocked_stays_and_jobs() {
        let mut desired = crate::council::types::DesiredState::default();
        let apps = [
            (
                "web",
                spec(r#"image = "web:1""#),
                vec![placed("n1", 0), placed("n2", 1)],
            ),
            ("db", with_volume("db:1", None), vec![placed("n1", 0)]),
            (
                "ship",
                spec("image = \"ship:1\"\nreplicas = \"*\"\n"),
                vec![placed("n1", 0), placed("n2", 1)],
            ),
            ("api", spec(r#"image = "api:1""#), vec![placed("n2", 0)]),
        ];
        for (name, app_spec, placements) in apps {
            let app = AppId::new(name, "default");
            desired.apps.insert(app.clone(), app_spec);
            desired.scheduling.insert(app, placements);
        }
        assert!(
            status(&desired, "n1", 0, Some(NodeActivity::default())).is_none(),
            "not draining"
        );
        draining(&mut desired, "n1", false);

        let drain = status(&desired, "n1", 120, Some(NodeActivity::default())).unwrap();
        assert_eq!(drain.phase, DrainPhase::Draining);
        assert_eq!(drain.deadline_unix_secs, 160);
        assert_eq!(
            drain.moving,
            vec![DrainWorkload {
                app: AppId::new("web", "default"),
                ordinal: 0
            }]
        );
        assert_eq!(
            drain.blocked,
            vec![BlockedWorkload {
                app: AppId::new("db", "default"),
                ordinal: 0,
                blocker: Blocker::ManagedVolume,
            }]
        );
        assert_eq!(drain.stays.len(), 1);
        assert!(drain.jobs.is_empty());

        // Past the deadline with work left: timed out, nothing dropped.
        let late = status(&desired, "n1", 160, Some(NodeActivity::default())).unwrap();
        assert_eq!(late.phase, DrainPhase::TimedOut);
        assert_eq!(late.blocked.len(), 1);

        // The web replica moved and the db was forced off: drained, with
        // the daemon still there.
        let web = AppId::new("web", "default");
        desired
            .scheduling
            .insert(web, vec![placed("n2", 1), placed("n3", 2)]);
        let db = AppId::new("db", "default");
        let stops = forced_stops(&desired, "n1", DrainOptions::default());
        assert_eq!(
            stops,
            vec![ForcedStop {
                app: db.clone(),
                ordinal: 0,
                blocker: Blocker::ManagedVolume,
                reason: None,
                replicas_at_stop: 1,
            }]
        );
        desired.scheduling.insert(db.clone(), Vec::new());
        desired.drains.get_mut("n1").unwrap().forced_stops = stops;
        let done = status(&desired, "n1", 500, Some(NodeActivity::default())).unwrap();
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
        assert_eq!(done.stopped.len(), 1);
        assert_eq!(done.stays.len(), 1);
        assert_eq!(held_stop_count(&desired, &db, 1), 1);
        assert_eq!(
            held_stop_count(&desired, &AppId::new("api", "default"), 1),
            0
        );
    }

    /// The review of #3090 (M2): the node isn't drained while it still runs
    /// a replica the drain moved off it, or while there's no fresh report
    /// from it to say it doesn't.
    #[test]
    fn a_node_is_drained_only_once_its_own_report_shows_the_moved_replica_gone() {
        let mut desired = crate::council::types::DesiredState::default();
        let web = AppId::new("web", "default");
        let ship = AppId::new("ship", "default");
        desired.apps.insert(web.clone(), spec(r#"image = "web:1""#));
        desired
            .apps
            .insert(ship.clone(), spec("image = \"ship:1\"\nreplicas = \"*\"\n"));
        // The web replica has moved to n2; the daemon's copy stays on n1.
        desired
            .scheduling
            .insert(web.clone(), vec![placed("n2", 1)]);
        desired
            .scheduling
            .insert(ship.clone(), vec![placed("n1", 0)]);
        draining(&mut desired, "n1", false);
        let runs = |workloads: &[(&AppId, u32)]| {
            Some(NodeActivity {
                replicas: workloads
                    .iter()
                    .map(|(app, ordinal)| DrainWorkload {
                        app: (*app).clone(),
                        ordinal: *ordinal,
                    })
                    .collect(),
                job_chunks: BTreeMap::new(),
            })
        };

        let stopping = status(&desired, "n1", 120, runs(&[(&web, 0), (&ship, 0)])).unwrap();
        assert_eq!(stopping.phase, DrainPhase::Draining);
        assert_eq!(
            stopping.stopping,
            vec![DrainWorkload {
                app: web.clone(),
                ordinal: 0
            }]
        );
        let unheard = status(&desired, "n1", 120, None).unwrap();
        assert_eq!(unheard.phase, DrainPhase::Draining);
        assert!(unheard.awaiting_report);

        let done = status(&desired, "n1", 120, runs(&[(&ship, 0)])).unwrap();
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
        assert!(done.stopping.is_empty() && !done.awaiting_report);
    }

    /// #3098, found by #656's exit test on the quickstart cluster: a forced
    /// drain records its stops in the entry that forces it, and the leader
    /// drops their placements a pass later. In between, the first answer
    /// listed the replica as both blocked and stopped. It is neither
    /// blocked nor gone: it's stopping, and the node isn't drained.
    #[test]
    fn a_forced_stop_still_placed_is_stopping_not_blocked_and_not_drained() {
        let mut desired = crate::council::types::DesiredState::default();
        let db = AppId::new("db", "default");
        desired.apps.insert(db.clone(), with_volume("db:1", None));
        desired.scheduling.insert(db.clone(), vec![placed("n1", 0)]);
        draining(&mut desired, "n1", true);
        desired.drains.get_mut("n1").unwrap().forced_stops =
            forced_stops(&desired, "n1", DrainOptions::default());
        let replica = DrainWorkload {
            app: db.clone(),
            ordinal: 0,
        };
        let runs = |replicas: Vec<DrainWorkload>| {
            Some(NodeActivity {
                replicas,
                job_chunks: BTreeMap::new(),
            })
        };

        // The first answer: the placement is still there, and the node
        // still runs the replica.
        let first = status(&desired, "n1", 120, runs(vec![replica.clone()])).unwrap();
        assert!(first.blocked.is_empty(), "{first:?}");
        assert_eq!(first.stopping, vec![replica.clone()]);
        assert_eq!(first.stopped.len(), 1);
        assert_eq!(first.phase, DrainPhase::Draining);
        // What `relish drain --force --no-wait -o json` prints.
        let json = serde_json::to_value(&first).unwrap();
        assert_eq!(json["phase"], "draining");
        assert_eq!(json["blocked"], serde_json::json!([]));
        assert_eq!(json["stopping"].as_array().map(Vec::len), Some(1));
        assert_eq!(json["stopping"][0]["ordinal"], 0);
        assert_eq!(json["stopped"][0]["blocker"], "managed_volume");

        // Still placed, whatever the node's report says: not drained.
        let unreported = status(&desired, "n1", 120, runs(Vec::new())).unwrap();
        assert_eq!(unreported.stopping, vec![replica.clone()]);
        assert_eq!(unreported.phase, DrainPhase::Draining);

        // The pass dropped the placement and the node hasn't stopped it.
        desired.scheduling.insert(db.clone(), Vec::new());
        let dropped = status(&desired, "n1", 120, runs(vec![replica.clone()])).unwrap();
        assert_eq!(dropped.stopping, vec![replica]);
        assert_eq!(dropped.phase, DrainPhase::Draining);

        // Gone from the node: drained, and listed as a forced stop.
        let done = status(&desired, "n1", 120, runs(Vec::new())).unwrap();
        assert!(done.stopping.is_empty() && done.blocked.is_empty());
        assert_eq!(done.stopped.len(), 1);
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
    }

    /// The leader's reports with a fresh one from `node` that lists
    /// `default/web` replica 3.
    fn reports_with(node: &NodeId) -> crate::reporting::aggregator::AggregatedState {
        use crate::reporting::types::{
            AppResourceUsage, ReportHealthStatus, ResourceUsage, RunningApp, StateReport,
        };
        let report = StateReport {
            has_buildah: false,
            node_id: node.clone(),
            timestamp: std::time::SystemTime::now(),
            running_apps: vec![RunningApp {
                execution: None,
                app_name: "web".into(),
                namespace: "default".into(),
                instance_id: 3,
                image: "web:1".into(),
                port: None,
                health_status: ReportHealthStatus::Healthy,
                uptime: std::time::Duration::from_secs(1),
                resource_usage: AppResourceUsage::default(),
            }],
            cached_specs: vec![],
            rollouts: Vec::new(),
            resource_usage: ResourceUsage {
                cpu_used_millicores: 0,
                memory_used_mb: 0,
                disk_used_mb: 0,
                gpu_used: 0,
                gpu_total: 0,
                allocated_ports: vec![],
                cpu_total_millicores: 1000,
                memory_total_mb: 1024,
            },
            event_log: vec![],
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
        };
        let mut reports = crate::reporting::aggregator::AggregatedState::default();
        reports.reports.insert(node.clone(), report);
        reports.receive_deadlines.insert(
            node.clone(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        reports
    }

    /// #3098: the drain's API and the OS rollout build a node's activity
    /// from the same two sources with this one function. A chunk count the
    /// leader can't vouch for stays unknown, and so does a stale report;
    /// only a node that has gone is taken to run nothing.
    #[test]
    fn a_nodes_activity_is_unknown_unless_its_report_and_its_chunk_count_are_both_fresh() {
        let node = NodeId::new("n1");
        let reports = reports_with(&node);
        let web = DrainWorkload {
            app: AppId::new("web", "default"),
            ordinal: 3,
        };

        assert_eq!(
            node_activity(
                &reports,
                &node,
                Some(BTreeMap::from([(7, 2)])),
                NodePresence::Present
            ),
            Some(NodeActivity {
                replicas: vec![web],
                job_chunks: BTreeMap::from([(7, 2)]),
            })
        );
        assert_eq!(
            node_activity(&reports, &node, None, NodePresence::Present),
            None,
            "an unknown chunk count is not zero"
        );
        let mut stale = reports.clone();
        stale.stale_nodes.insert(node.clone());
        assert_eq!(
            node_activity(&stale, &node, Some(BTreeMap::new()), NodePresence::Present),
            None
        );
        let unheard = crate::reporting::aggregator::AggregatedState::default();
        assert_eq!(
            node_activity(
                &unheard,
                &node,
                Some(BTreeMap::new()),
                NodePresence::Present
            ),
            None
        );

        // A node that has gone runs nothing, whatever is missing.
        assert_eq!(
            node_activity(&unheard, &node, None, NodePresence::Gone),
            Some(NodeActivity::default())
        );
    }

    /// The review of #3134: the API took "not among the live members" for
    /// "gone", and its live members are the `Alive` ones only. A draining
    /// node that missed one probe (`Suspect`) then had an empty activity,
    /// and its drain read `drained` while it still ran everything. Only a
    /// node gossip confirmed dead or saw leave, or one an operator
    /// retired, has gone.
    #[test]
    fn a_suspect_node_is_not_gone_and_its_drain_is_not_drained() {
        use crate::mustard::state::NodeState;
        let node = NodeId::new("n1");
        let unheard = crate::reporting::aggregator::AggregatedState::default();
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let status_for = |presence| {
            let activity = node_activity(&unheard, &node, None, presence);
            status(&desired, "n1", 120, activity).unwrap()
        };

        for (gossip, retired) in [
            (Some(NodeState::Suspect), false),
            (Some(NodeState::Alive), false),
            // Unknown to the roster isn't proof it has stopped.
            (None, false),
        ] {
            let presence = NodePresence::of(gossip, retired);
            assert_eq!(presence, NodePresence::Present, "{gossip:?}");
            assert_eq!(node_activity(&unheard, &node, None, presence), None);
            let waiting = status_for(presence);
            assert!(waiting.awaiting_report, "{gossip:?}");
            assert_eq!(waiting.phase, DrainPhase::Draining, "{gossip:?}");
        }

        for (gossip, retired) in [
            (Some(NodeState::Dead), false),
            (Some(NodeState::Left), false),
            // Retired: an operator said it has stopped, whatever gossip
            // last saw, and a retired node isn't in the roster at all.
            (None, true),
            (Some(NodeState::Suspect), true),
        ] {
            let presence = NodePresence::of(gossip, retired);
            assert_eq!(presence, NodePresence::Gone, "{gossip:?} {retired}");
            assert_eq!(
                node_activity(&unheard, &node, None, presence),
                Some(NodeActivity::default())
            );
            assert_eq!(status_for(presence).phase, DrainPhase::Drained);
        }
    }

    /// The integration check of #3134: once a node is drained, its status
    /// stays `drained` while the leader keeps calling it, round after
    /// round, with a call out or not. Before, every call made the node's
    /// chunk count unknown until it answered, and the phase flapped to
    /// `draining`. A requeue in between still makes it wait.
    #[test]
    fn a_drained_node_stays_drained_while_the_leader_keeps_calling_it() {
        use crate::bun::task_array_leader::{HeldSet, LiveChunkCounts};
        use crate::meat::task_array::ChunkId;
        let node = NodeId::new("n1");
        let mut reports = reports_with(&node);
        reports.reports.get_mut(&node).unwrap().running_apps.clear();
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let phase = |live: &LiveChunkCounts| {
            let activity = node_activity(
                &reports,
                &node,
                live.of(&node).cloned(),
                NodePresence::Present,
            );
            status(&desired, "n1", 120, activity).unwrap().phase
        };
        let nothing = HeldSet::new();
        let held: HeldSet = [(7, ChunkId(0), 1)].into_iter().collect();

        let mut live = LiveChunkCounts::default();
        assert_eq!(phase(&live), DrainPhase::Draining, "not heard from yet");
        // The drain takes its chunk back, and the node stops it.
        live.asked(&node, &held);
        live.answered(&node, BTreeMap::from([(7, 1)]));
        assert_eq!(phase(&live), DrainPhase::Draining);
        // A call that names a chunk leaves the count unknown while it is
        // out, even one naming the same chunk again (the review of #3153).
        live.asked(&node, &held);
        assert_eq!(phase(&live), DrainPhase::Draining);
        live.answered(&node, BTreeMap::from([(7, 1)]));
        live.asked(&node, &nothing);
        assert_eq!(phase(&live), DrainPhase::Draining, "told, not answered");
        live.answered(&node, BTreeMap::new());
        assert_eq!(phase(&live), DrainPhase::Drained);

        // Sync rounds go on, for the runs other nodes still work on.
        for _round in 0..5 {
            live.asked(&node, &nothing);
            assert_eq!(phase(&live), DrainPhase::Drained, "a call is out");
            live.answered(&node, BTreeMap::new());
            assert_eq!(phase(&live), DrainPhase::Drained);
        }
    }

    /// #3098: a requeued chunk leaves the node in the council's state the
    /// moment it's requeued, while the node still runs its tasks. The node
    /// isn't drained until it says it runs no chunk.
    #[test]
    fn a_node_is_drained_only_once_it_has_stopped_the_chunks_the_drain_took_back() {
        let mut desired = crate::council::types::DesiredState::default();
        draining(&mut desired, "n1", false);
        let running = |job_chunks: &[(u64, u64)]| {
            Some(NodeActivity {
                replicas: Vec::new(),
                job_chunks: job_chunks.iter().copied().collect(),
            })
        };

        // The review of #3125 (F2): the status names each run, so an
        // operator can tell which one the node is stuck on.
        let stopping = status(&desired, "n1", 120, running(&[(9, 2), (7, 1)])).unwrap();
        assert!(stopping.jobs.is_empty(), "the council holds none there");
        assert_eq!(
            stopping.job_chunks_running,
            vec![
                RunningChunks {
                    batch_id: 7,
                    job: None,
                    chunks: 1,
                },
                RunningChunks {
                    batch_id: 9,
                    job: None,
                    chunks: 2,
                },
            ]
        );
        assert_eq!(stopping.phase, DrainPhase::Draining);
        let json = serde_json::to_value(&stopping).unwrap();
        assert_eq!(
            json["job_chunks_running"],
            serde_json::json!([
                { "batch_id": 7, "job": null, "chunks": 1 },
                { "batch_id": 9, "job": null, "chunks": 2 },
            ])
        );
        let late = status(&desired, "n1", 160, running(&[(9, 2)])).unwrap();
        assert_eq!(late.phase, DrainPhase::TimedOut);

        // Unknown is not "none": no list, and the status says it waits.
        let unknown = status(&desired, "n1", 120, None).unwrap();
        assert!(unknown.job_chunks_running.is_empty() && unknown.awaiting_report);
        assert_eq!(unknown.phase, DrainPhase::Draining);

        // A run listed with no chunk left doesn't hold the drain.
        let done = status(&desired, "n1", 120, running(&[(9, 0)])).unwrap();
        assert!(done.job_chunks_running.is_empty());
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
        let done = status(&desired, "n1", 120, running(&[])).unwrap();
        assert_eq!(done.phase, DrainPhase::Drained, "{done:?}");
    }

    #[test]
    fn the_record_serialises_with_its_forced_stops() {
        let record = DrainRecord {
            set_by: "alice".into(),
            owner: DrainOwner::Operator,
            started_at_unix_secs: 1,
            timeout_secs: 2,
            force: true,
            forced_stops: vec![ForcedStop {
                app: AppId::new("db", "default"),
                ordinal: 0,
                blocker: Blocker::HostPath,
                reason: None,
                replicas_at_stop: 1,
            }],
            move_volumes: false,
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["forced_stops"][0]["blocker"], "host_path");
        let back: DrainRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back, record);
    }

    fn step(ordinal: u32, from: &str, holder: StepHolder, unavailable: u32) -> ReplicaStep {
        ReplicaStep {
            ordinal,
            from: from.to_string(),
            holder,
            unavailable,
            surge: 1,
            granted_at_unix_ms: u64::from(ordinal),
        }
    }

    /// A rollout with one step in flight that spends `unavailable`.
    fn rollout_spending(unavailable: u32) -> crate::meat::deploy_types::ClusterRollout {
        use crate::meat::deploy_types::{ClusterRollout, NodeStep, RolloutBudget, RolloutKind};
        ClusterRollout {
            id: 1,
            fingerprint: "v2".into(),
            image: None,
            kind: RolloutKind::Deploy,
            budget: RolloutBudget {
                max_surge: 0,
                max_unavailable: unavailable,
            },
            started_at_unix_ms: 1,
            steps: vec![NodeStep {
                node: "n5".into(),
                fingerprint: "v2".into(),
                surge: 0,
                unavailable,
                granted_at_unix_ms: 1,
                finished_at_unix_ms: None,
            }],
            steps_dropped: 0,
            outcome: None,
            finished_at_unix_ms: None,
        }
    }

    fn view(ordinal: u32, node: &str, serving: Option<bool>) -> ReplicaView {
        ReplicaView {
            ordinal,
            node: node.to_string(),
            serving,
        }
    }

    /// Plan one app's steps with `n1` draining.
    fn plan(
        want: usize,
        max_unavailable: u32,
        roll_unavailable: u32,
        rollouts: &AppRollouts,
        replicas: &[ReplicaView],
    ) -> StepPlan {
        plan_app_steps(&StepInputs {
            want,
            max_unavailable,
            moves: true,
            roll_unavailable,
            rollouts: Some(rollouts),
            replicas,
            draining: &BTreeSet::from(["n1".to_string()]),
            now_unix_ms: 50,
        })
    }

    /// Commit `plan` to `rollouts` as the council would.
    fn commit(rollouts: &mut AppRollouts, plan: StepPlan) {
        let advance = crate::meat::deploy_types::RolloutAdvance {
            relocate: plan.relocate,
            relocated: plan.relocated,
            ..crate::meat::deploy_types::RolloutAdvance::new(
                AppId::new("web", "default"),
                rollouts.generation,
                50,
            )
        };
        rollouts.advance(&advance, "unused").unwrap();
    }

    /// #3098: the leader grants a step to a leaving replica only when the
    /// drain's rule lets it stop, and the step says what its stop costs.
    #[test]
    fn a_leaving_replica_gets_its_step_once_its_replacement_serves() {
        let rollouts = AppRollouts::default();
        // No replacement placed: no step.
        assert!(plan(1, 0, 0, &rollouts, &[view(0, "n1", Some(true))]).is_empty());
        // Placed, still starting: no step.
        let starting = [view(0, "n1", Some(true)), view(1, "n2", Some(false))];
        assert!(plan(1, 0, 0, &rollouts, &starting).is_empty());
        // Serving: the old replica may stop, and stopping it costs nothing.
        let serving = [view(0, "n1", Some(true)), view(1, "n2", Some(true))];
        let granted = plan(1, 0, 0, &rollouts, &serving);
        assert_eq!(
            granted.relocate,
            vec![ReplicaStep {
                ordinal: 0,
                from: "n1".into(),
                holder: StepHolder::Drain,
                unavailable: 0,
                surge: 1,
                granted_at_unix_ms: 50,
            }]
        );
        assert!(granted.relocated.is_empty());
    }

    /// With `max_unavailable = 1`, one of two leaving replicas may stop
    /// before its replacement serves. Its step spends the 1, so the other
    /// waits; and a rollout step or a move's step that already spends it
    /// leaves the drain nothing.
    #[test]
    fn a_step_that_stops_a_replica_early_spends_the_budget() {
        let replicas = [
            view(0, "n1", Some(true)),
            view(1, "n1", Some(true)),
            view(2, "n2", Some(true)),
            view(3, "n3", Some(true)),
            view(4, "n2", Some(false)),
            view(5, "n3", Some(false)),
        ];
        let mut rollouts = AppRollouts::default();
        let granted = plan(4, 1, 0, &rollouts, &replicas);
        assert_eq!(granted.relocate.len(), 1, "{granted:?}");
        assert_eq!(
            (granted.relocate[0].ordinal, granted.relocate[0].unavailable),
            (1, 1)
        );

        // A rollout's step in flight spends it instead.
        assert!(plan(4, 1, 1, &rollouts, &replicas).is_empty());
        // So does a move's.
        rollouts
            .relocating
            .push(step(9, "n4", StepHolder::Move { id: 3 }, 1));
        assert!(plan(4, 1, 0, &rollouts, &replicas).is_empty());
        rollouts.relocating.clear();

        // Committed: replica 1 counts as stopped, whether the pass has
        // dropped it yet or not, so replica 0 gets no step and replica 1
        // no second one.
        commit(&mut rollouts, granted);
        assert!(plan(4, 1, 0, &rollouts, &replicas).is_empty());
    }

    /// A step that spent nothing is released once the pass has dropped its
    /// replica. One that spent 1 is held until the app is no longer short
    /// of that replica, and then the next replica's step is granted in the
    /// same plan.
    #[test]
    fn a_step_is_released_when_the_app_is_no_longer_short_of_its_replica() {
        let mut rollouts = AppRollouts::default();
        rollouts
            .relocating
            .push(step(7, "n1", StepHolder::Drain, 0));
        let moved = [view(1, "n2", Some(true))];
        assert_eq!(plan(1, 0, 0, &rollouts, &moved).relocated, [7]);

        // Replica 1 stopped early (its step spends 1); replica 0 waits.
        let mut rollouts = AppRollouts::default();
        rollouts
            .relocating
            .push(step(1, "n1", StepHolder::Drain, 1));
        let short = [
            view(0, "n1", Some(true)),
            view(2, "n2", Some(true)),
            view(3, "n3", Some(true)),
            view(4, "n2", Some(false)),
            view(5, "n3", Some(false)),
        ];
        assert!(plan(4, 1, 0, &rollouts, &short).is_empty());

        // A replacement serves: the app has its four, so the step is
        // released, and replica 0 may now stop early in its turn.
        let caught_up = [
            view(0, "n1", Some(true)),
            view(2, "n2", Some(true)),
            view(3, "n3", Some(true)),
            view(4, "n2", Some(true)),
            view(5, "n3", Some(false)),
        ];
        let next = plan(4, 1, 0, &rollouts, &caught_up);
        assert_eq!(next.relocated, [1]);
        assert_eq!(next.relocate.len(), 1);
        assert_eq!(
            (next.relocate[0].ordinal, next.relocate[0].unavailable),
            (0, 1)
        );
        commit(&mut rollouts, next);
        assert_eq!(rollouts.unavailable_in_flight(), 1);
    }

    /// The review of #3124 (D3): replicas reported not serving cost nothing
    /// to stop, so nothing bounded how many went in one tick. A health
    /// check that flaps on a whole node would have stopped every replica
    /// there at once. With the app at its budget, they go one at a time,
    /// and only while no other drain step is held.
    #[test]
    fn replicas_reported_not_serving_stop_one_at_a_time_at_the_budget() {
        let mut rollouts = AppRollouts::default();
        // Three leaving replicas all read not serving; their replacements
        // are placed and starting. No budget to spare.
        let replicas = [
            view(0, "n1", Some(false)),
            view(1, "n1", Some(false)),
            view(2, "n1", Some(false)),
            view(3, "n2", Some(false)),
            view(4, "n3", Some(false)),
            view(5, "n2", Some(false)),
        ];
        let first = plan(3, 0, 0, &rollouts, &replicas);
        assert_eq!(first.relocate.len(), 1, "{first:?}");
        assert_eq!(first.relocate[0].unavailable, 0);
        commit(&mut rollouts, first);
        // Its step is still held: the next waits.
        assert!(plan(3, 0, 0, &rollouts, &replicas).is_empty());

        // With budget to spare (the app is short by three of a budget of
        // five), they aren't held back.
        let spare = plan(3, 5, 0, &AppRollouts::default(), &replicas);
        assert_eq!(spare.relocate.len(), 3, "{spare:?}");
    }

    /// A step keeps the price it was granted at until it's released. If a
    /// replica comes back before the pass has used the step, the serving
    /// count alone would let a second replica stop early; the ledger
    /// wouldn't. The second waits for the pass (found by
    /// `a_drain_and_a_rollout_spend_one_budget` at 20,000 cases).
    #[test]
    fn a_step_not_yet_used_holds_its_price_against_the_next_grant() {
        let rollouts = AppRollouts {
            relocating: vec![step(3, "n1", StepHolder::Drain, 1)],
            ..AppRollouts::default()
        };
        // Replica 3 holds its step and still runs; the three others serve,
        // so by the serving count replica 0 could stop early too.
        let replicas = [
            view(0, "n1", Some(true)),
            view(3, "n1", Some(true)),
            view(1, "n2", Some(true)),
            view(2, "n3", Some(true)),
            view(4, "n2", Some(false)),
        ];
        assert!(plan(3, 1, 0, &rollouts, &replicas).is_empty());
        // With two to spare it may.
        let granted = plan(3, 2, 0, &rollouts, &replicas);
        assert_eq!(granted.relocate.len(), 1);
        assert_eq!(
            (granted.relocate[0].ordinal, granted.relocate[0].unavailable),
            (0, 1)
        );
        // The pass has stopped replica 3 and the app has its three: the
        // step is released and replica 0 gets its own in the same plan.
        let stopped = [
            view(0, "n1", Some(true)),
            view(1, "n2", Some(true)),
            view(2, "n3", Some(true)),
            view(4, "n2", Some(false)),
        ];
        let next = plan(3, 1, 0, &rollouts, &stopped);
        assert_eq!(next.relocated, [3]);
        assert_eq!(next.relocate.len(), 1);
    }

    /// A drain's steps go when the drain ends, when the app stops, and
    /// when the app no longer moves. A move's step is never the drain's to
    /// release. Nothing here reads a clock: a drain past its timeout keeps
    /// its steps.
    #[test]
    fn a_drains_steps_are_released_with_the_drain_or_the_app() {
        let rollouts = AppRollouts {
            relocating: vec![
                step(0, "n1", StepHolder::Drain, 1),
                step(1, "n9", StepHolder::Drain, 1),
                step(2, "n1", StepHolder::Move { id: 3 }, 1),
            ],
            ..AppRollouts::default()
        };
        let replicas = [
            view(0, "n1", Some(true)),
            view(1, "n9", Some(true)),
            view(2, "n1", Some(true)),
            view(3, "n2", Some(false)),
        ];
        // n9's drain has ended; n1's step waits for the pass.
        assert_eq!(plan(3, 1, 0, &rollouts, &replicas).relocated, [1]);

        let inputs = |want: usize, moves: bool| {
            let draining = BTreeSet::from(["n1".to_string(), "n9".to_string()]);
            plan_app_steps(&StepInputs {
                want,
                max_unavailable: 1,
                moves,
                roll_unavailable: 0,
                rollouts: Some(&rollouts),
                replicas: &replicas,
                draining: &draining,
                now_unix_ms: u64::MAX,
            })
        };
        // Still draining, however late the clock: nothing changes.
        assert!(inputs(3, true).is_empty());
        // Stopped: both of the drains' steps go, and nothing is granted.
        let stopped = inputs(0, true);
        assert_eq!(stopped.relocated, [0, 1]);
        assert!(stopped.relocate.is_empty());
        // The app gained a volume, so it no longer moves: the same.
        assert_eq!(inputs(3, false).relocated, [0, 1]);
    }

    /// The pass stops only a replica that holds a committed step from its
    /// own node, and a rollout step in flight raises the floor under it.
    #[test]
    fn the_pass_stops_only_a_replica_that_holds_a_step() {
        let replica = Leaving {
            ordinal: 0,
            serving: true,
        };
        let mut rollouts = AppRollouts::default();
        // The replacement serves, but no step is committed: it stays.
        assert!(stoppable(&[(replica, "n1")], Some(&rollouts), 1, 1, 0, 0).is_empty());
        assert!(stoppable(&[(replica, "n1")], None, 1, 1, 0, 0).is_empty());
        // A step for the same ordinal on another node isn't its leave.
        rollouts.relocating = vec![step(0, "n9", StepHolder::Drain, 0)];
        assert!(stoppable(&[(replica, "n1")], Some(&rollouts), 1, 1, 0, 0).is_empty());
        rollouts.relocating = vec![step(0, "n1", StepHolder::Move { id: 1 }, 0)];
        assert!(stoppable(&[(replica, "n1")], Some(&rollouts), 1, 1, 0, 0).is_empty());

        rollouts.relocating = vec![step(0, "n1", StepHolder::Drain, 0)];
        assert_eq!(
            stoppable(&[(replica, "n1")], Some(&rollouts), 1, 1, 0, 0),
            BTreeSet::from([0])
        );
        // The rule still holds: the replacement stopped serving since.
        assert!(stoppable(&[(replica, "n1")], Some(&rollouts), 0, 1, 0, 0).is_empty());

        // Two replicas, `max_unavailable = 1`: the step lets it stop
        // before its replacement serves, unless a rollout step spends the
        // 1 first.
        assert_eq!(
            stoppable(&[(replica, "n1")], Some(&rollouts), 1, 2, 1, 0),
            BTreeSet::from([0])
        );
        rollouts.active = Some(rollout_spending(1));
        assert!(stoppable(&[(replica, "n1")], Some(&rollouts), 1, 2, 1, 0).is_empty());

        // A stopped app keeps nothing serving: no step is needed.
        assert_eq!(
            stoppable(&[(replica, "n1")], None, 0, 0, 0, 0),
            BTreeSet::from([0])
        );
    }

    /// A replica with a step isn't starved by a higher ordinal with none:
    /// the rule is asked about the replicas that may stop, and the others
    /// count as staying.
    #[test]
    fn a_stepped_replica_stops_ahead_of_a_higher_ordinal_without_a_step() {
        let leaving = [
            (
                Leaving {
                    ordinal: 0,
                    serving: true,
                },
                "n1",
            ),
            (
                Leaving {
                    ordinal: 5,
                    serving: true,
                },
                "n1",
            ),
        ];
        let rollouts = AppRollouts {
            relocating: vec![step(0, "n1", StepHolder::Drain, 0)],
            ..AppRollouts::default()
        };
        // Three wanted, two serve elsewhere: one of the two may stop.
        assert_eq!(
            stoppable(&leaving, Some(&rollouts), 2, 3, 0, 0),
            BTreeSet::from([0])
        );
    }

    fn leaving() -> impl Strategy<Value = Vec<Leaving>> {
        prop::collection::btree_map(0u32..32, any::<bool>(), 0..8).prop_map(|replicas| {
            replicas
                .into_iter()
                .map(|(ordinal, serving)| Leaving { ordinal, serving })
                .collect()
        })
    }

    proptest! {
        /// #656's property: whatever is serving, whatever the budget and
        /// however few replacements found room, the stops a pass makes
        /// never leave the app with fewer serving replicas than its budget,
        /// unless it already had fewer, and then it loses none.
        #[test]
        fn a_drain_never_takes_an_app_below_its_budget(
            leaving in leaving(),
            serving_staying in 0usize..8,
            floor in 0usize..12,
            must_keep in 0usize..8,
        ) {
            let released = releasable(&leaving, serving_staying, floor, must_keep);
            let serving_before =
                serving_staying + leaving.iter().filter(|l| l.serving).count();
            let serving_after = serving_before
                - leaving
                    .iter()
                    .filter(|l| l.serving && released.contains(&l.ordinal))
                    .count();
            prop_assert!(serving_after >= floor.min(serving_before));
            prop_assert!(leaving.len() - released.len() >= must_keep.min(leaving.len()));
            for ordinal in &released {
                prop_assert!(leaving.iter().any(|l| l.ordinal == *ordinal));
            }
        }

        /// The same property with a rollout's steps in flight (#3098): the
        /// pass stops only replicas that hold a drain's step, and what the
        /// rollout's steps and a move's steps spend comes off what the
        /// drain may. So the stops never leave fewer serving replicas than
        /// the app's count less what's left of `max_unavailable`, unless it
        /// already had fewer, and then it loses none.
        #[test]
        fn a_drain_beside_a_rollout_never_takes_an_app_below_its_budget(
            leaving in leaving(),
            stepped in prop::collection::vec(any::<bool>(), 8),
            serving_staying in 0usize..8,
            want in 1usize..12,
            max_unavailable in 0u32..4,
            roll_unavailable in 0u32..4,
            move_unavailable in 0u32..3,
            must_keep in 0usize..8,
        ) {
            let mut rollouts = AppRollouts {
                active: Some(rollout_spending(roll_unavailable)),
                ..AppRollouts::default()
            };
            for (replica, stepped) in leaving.iter().zip(&stepped) {
                if *stepped {
                    rollouts.relocating.push(step(replica.ordinal, "n1", StepHolder::Drain, 1));
                }
            }
            if move_unavailable > 0 {
                rollouts
                    .relocating
                    .push(step(900, "n7", StepHolder::Move { id: 1 }, move_unavailable));
            }
            let on_node: Vec<(Leaving, &str)> =
                leaving.iter().map(|replica| (*replica, "n1")).collect();
            let stops = stoppable(
                &on_node,
                Some(&rollouts),
                serving_staying,
                want,
                max_unavailable,
                must_keep,
            );
            let serving_before =
                serving_staying + leaving.iter().filter(|l| l.serving).count();
            let serving_after = serving_before
                - leaving
                    .iter()
                    .filter(|l| l.serving && stops.contains(&l.ordinal))
                    .count();
            let left = max_unavailable.saturating_sub(roll_unavailable + move_unavailable);
            let floor = want.saturating_sub(left as usize);
            prop_assert!(serving_after >= floor.min(serving_before));
            prop_assert!(leaving.len() - stops.len() >= must_keep.min(leaving.len()));
            for ordinal in &stops {
                prop_assert!(
                    rollouts.replica_step(*ordinal).is_some(),
                    "replica {ordinal} stopped with no step"
                );
            }
        }

        /// Stopping is never held back without cause: a replica that serves
        /// nothing always stops when the room allows.
        #[test]
        fn a_replica_serving_nothing_is_never_held_by_the_budget(
            leaving in leaving(),
            serving_staying in 0usize..8,
            floor in 0usize..12,
        ) {
            let released = releasable(&leaving, serving_staying, floor, 0);
            for replica in leaving.iter().filter(|l| !l.serving) {
                prop_assert!(released.contains(&replica.ordinal));
            }
        }
    }
}
