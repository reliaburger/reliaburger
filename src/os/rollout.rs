//! Rolling an OS update across the fleet (docs/plans/2026-10-01-plan-
//! appliance-product.md, W6).
//!
//! The leader walks the nodes one at a time, workers first, then council
//! members (only while the council can spare a voter), and itself last.
//! For each node it drains it through the same drain `relish drain` starts
//! (#656, #661): the council writes the node's drain record in the entry
//! that moves the node to `Draining`, so the drain planner surges each
//! replica that can move onto another node, preferring nodes already on the
//! target, and never takes an app below its budget. The leader waits until
//! the drain has nothing left that moves, then tells the node to stage the
//! target version (`POST /v1/os/stage`). The node downloads and checks the release, lets
//! `systemd-sysupdate` write it into its spare slot and reboots. The leader
//! then polls `/v1/version` until the node reports the target version and
//! healthy, and moves on. A node that boots back into its old version (the
//! new one failed its boot checks on both tries and systemd-boot fell back)
//! or doesn't come back in time pauses the rollout for the operator. So does
//! a drain that doesn't finish in time, naming what's left; that node stays
//! cordoned and its drain carries on.
//!
//! The whole rollout lives in Raft (`DesiredState::os_rollout`), so when the
//! leader reboots itself, the next leader picks up where the record says.
//! [`step`] is pure apart from the [`OsControl`] calls, like the bun upgrade
//! orchestrator's, so every transition is tested without a cluster.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use crate::upgrade::orchestrator::DirectiveError;

use crate::cluster::drain::DrainStatus;

/// How long a node's drain may take before the rollout pauses on it
/// (#661): `relish drain`'s own default. A drain that can't finish (no room
/// elsewhere, a stop hook that outlasts it) is named for the operator,
/// rather than rebooting the node under the workloads it still runs.
pub const DRAIN_TIMEOUT: Duration =
    Duration::from_secs(crate::cluster::drain::DEFAULT_TIMEOUT_SECS);

/// How long a node may take from the stage directive to reporting the new
/// version: downloading about a gigabyte, writing it, and up to three boot
/// attempts before systemd-boot falls back.
pub const UPDATE_TIMEOUT: Duration = Duration::from_secs(45 * 60);

/// How long the leader keeps re-sending a stage directive that fails
/// transiently before it pauses the rollout.
pub const DIRECTIVE_RETRY_WINDOW: Duration = Duration::from_secs(120);

/// A cluster-wide OS rollout, as stored in Raft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsRollout {
    /// Unique per run; a resume gets a new one.
    pub rollout_id: String,
    /// The OS version every node should end up on (`YYYY.WW.N`).
    pub target: String,
    /// Where nodes read the signed channel that names the release.
    pub channel_url: String,
    pub phase: OsRolloutPhase,
    /// In the order they're updated: workers, council, the leader last.
    pub nodes: Vec<OsNodeRecord>,
    /// What the rollout has done so far, oldest first, at most
    /// [`MAX_STEPS`] (#3212). The timeline reads them from here.
    pub steps: Vec<OsRolloutStep>,
}

/// The most steps one rollout's record keeps; older ones are dropped.
/// About four a node, so a rollout of a hundred nodes keeps all of its
/// own, and twenty finished rollouts in `os_rollout_history` stay small.
pub const MAX_STEPS: usize = 512;

/// `GET /v1/os/rollout`: the rollout in progress, if any, and the
/// finished ones the council keeps, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsRollouts {
    pub active: Option<OsRollout>,
    pub history: Vec<OsRollout>,
}

/// One thing an OS rollout did, as its record keeps it (#3212).
///
/// The rollout reboots every node, the leader last, so anything held only
/// in a node's memory (its events ring) is lost exactly when an operator
/// wants to read the rollout back. The record lives in Raft and outlives
/// every reboot, so each step is written into it, in the same entry that
/// makes the change, and `relish timeline` reads them from there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsRolloutStep {
    /// Unix seconds.
    pub at: u64,
    /// The rollout's id when the step was taken: a resume renames it.
    pub rollout_id: String,
    /// The node it's about, if it's about one.
    pub node: Option<String>,
    /// What happened.
    pub change: OsRolloutChange,
    /// What happened, for a person.
    pub message: String,
}

/// What an [`OsRolloutStep`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsRolloutChange {
    /// The rollout started.
    Started,
    /// A node's drain started: the node is cordoned and its work moves.
    Draining,
    /// The node was told to stage the target and reboot.
    Updating,
    /// The node is rebooting, by its own word or by going quiet.
    Rebooting,
    /// The node is back on the target and healthy; the rollout uncordons
    /// it.
    Back,
    /// The rollout stopped for the operator.
    Paused,
    /// The operator resumed it, under a new id.
    Resumed,
    /// Every node is on the target.
    Completed,
    /// The operator aborted it.
    Aborted,
}

impl OsRolloutChange {
    /// The word the timeline uses for it, as serde writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Draining => "draining",
            Self::Updating => "updating",
            Self::Rebooting => "rebooting",
            Self::Back => "back",
            Self::Paused => "paused",
            Self::Resumed => "resumed",
            Self::Completed => "completed",
            Self::Aborted => "aborted",
        }
    }

    /// Whether the operator should look: the rollout stopped.
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Paused | Self::Aborted)
    }
}

/// Where the rollout as a whole is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsRolloutPhase {
    Running,
    /// Stopped for the operator: `relish os resume` or `abort`.
    Paused {
        reason: String,
    },
    Completed,
    Aborted {
        reason: String,
    },
}

impl OsRolloutPhase {
    /// Whether the rollout has ended, one way or the other.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Aborted { .. })
    }
}

/// One node's part in a rollout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsNodeRecord {
    pub node_id: String,
    /// The node's API address (`host:port`).
    pub address: String,
    /// A council voter: updated only while quorum can spare it.
    pub council: bool,
    /// The OS version the node had when the rollout started.
    pub from_version: String,
    pub phase: OsNodePhase,
    /// Unix seconds when `phase` began.
    pub since: u64,
    /// Unix seconds of the first transient directive failure in a row.
    pub retrying_since: Option<u64>,
    /// The operator chose to reboot it without waiting on its drain
    /// (`relish os resume --skip-drain`), after the drain stalled. It
    /// covers that drain only: it's cleared when the node leaves
    /// `Draining`, so a node retried after a failed update drains again
    /// (#3197).
    pub skip_drain: bool,
}

/// Where one node is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsNodePhase {
    /// Not started.
    Pending,
    /// Drained: the drain planner is moving its workloads away.
    Draining,
    /// Its drain didn't finish in time, and the rollout paused on it. The
    /// node stays cordoned and its drain carries on; a resume gives it a
    /// fresh timeout.
    DrainStalled {
        reason: String,
    },
    /// Told to stage the target; downloading, writing or rebooting.
    Updating,
    /// On the target version and healthy.
    Done,
    /// Already on the target version when the rollout started.
    Skipped,
    Failed {
        reason: String,
    },
}

/// How a rollout holds a node it has cordoned and drained, from the
/// rollout's record alone. A node's drain says what's left on it; this says
/// what the rollout is doing about it, which the drain can't: a pause is
/// latched in the record and outlives the work that caused it, and a node
/// that's rebooting looks, to its drain, like one that stopped reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RolloutHold {
    /// The rollout is running and the node is draining. `waits` is false
    /// when the operator told the rollout not to wait on this node's drain
    /// (`relish os resume --skip-drain`): it reboots with what's left.
    Draining { waits: bool },
    /// The node's drain ran out of time and the rollout paused on it. It
    /// stays paused until `relish os resume` or `relish os abort`, whatever
    /// the drain has done since.
    Stalled,
    /// The rollout told the node to update: it's staging, rebooting, or
    /// coming back.
    Updating,
}

impl OsRollout {
    /// Add a step at `at`, about `node`, under the rollout's current id,
    /// dropping the oldest once there are [`MAX_STEPS`].
    pub fn record(
        &mut self,
        at: u64,
        node: Option<&str>,
        change: OsRolloutChange,
        message: String,
    ) {
        self.steps.push(OsRolloutStep {
            at,
            rollout_id: self.rollout_id.clone(),
            node: node.map(str::to_string),
            change,
            message,
        });
        if self.steps.len() > MAX_STEPS {
            let excess = self.steps.len() - MAX_STEPS;
            self.steps.drain(..excess);
        }
    }

    /// End the rollout for the operator (`relish os abort`). Nodes keep
    /// whatever version they're on.
    pub fn abort(&mut self, now: u64, reason: &str) {
        self.phase = OsRolloutPhase::Aborted {
            reason: reason.to_string(),
        };
        let message = format!("OS rollout {} aborted: {reason}", self.rollout_id);
        self.record(now, None, OsRolloutChange::Aborted, message);
    }

    /// Whether `node_id`'s reboot is recorded since `since`, so a reboot
    /// seen on many ticks is one step.
    fn reboot_recorded(&self, node_id: &str, since: u64) -> bool {
        self.steps.iter().rev().any(|step| {
            step.change == OsRolloutChange::Rebooting
                && step.at >= since
                && step.node.as_deref() == Some(node_id)
        })
    }

    /// The nodes a running rollout holds cordoned: those draining or
    /// updating, each with when it entered its phase, in Unix milliseconds.
    /// The council writes them into the cordon record in the entry that
    /// changes the rollout (#2106).
    pub fn cordoned_nodes(&self) -> std::collections::BTreeMap<String, u64> {
        self.nodes
            .iter()
            .filter(|node| self.is_node_cordoned(&node.node_id))
            .map(|node| (node.node_id.clone(), node.since.saturating_mul(1000)))
            .collect()
    }

    /// Whether the scheduler should keep workloads off `node_id`: a
    /// running rollout is draining or updating it, or a paused one stopped
    /// on its drain. The council keeps the node's drain record for exactly
    /// these nodes too (#661).
    pub fn is_node_cordoned(&self, node_id: &str) -> bool {
        self.hold_on(node_id).is_some()
    }

    /// How this rollout holds `node_id`, or `None` when it doesn't: the
    /// one rule for which nodes it cordons and drains, and for what the
    /// drain's readers say it's doing with each.
    pub fn hold_on(&self, node_id: &str) -> Option<RolloutHold> {
        let node = self.nodes.iter().find(|node| node.node_id == node_id)?;
        match (&self.phase, &node.phase) {
            (OsRolloutPhase::Running, OsNodePhase::Draining) => Some(RolloutHold::Draining {
                waits: !node.skip_drain,
            }),
            (OsRolloutPhase::Running, OsNodePhase::Updating) => Some(RolloutHold::Updating),
            (OsRolloutPhase::Paused { .. }, OsNodePhase::DrainStalled { .. }) => {
                Some(RolloutHold::Stalled)
            }
            _ => None,
        }
    }

    /// The nodes a running rollout has already put on the target: done, or
    /// on it when the rollout started. The scheduler places a drained
    /// node's workloads on these first, so most move once per rollout,
    /// from an old image to a new one.
    pub fn updated_nodes(&self) -> BTreeSet<String> {
        if self.phase != OsRolloutPhase::Running {
            return BTreeSet::new();
        }
        self.nodes
            .iter()
            .filter(|node| matches!(node.phase, OsNodePhase::Done | OsNodePhase::Skipped))
            .map(|node| node.node_id.clone())
            .collect()
    }
}

/// What the leader tells a node to do (`POST /v1/os/stage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsDirective {
    pub rollout_id: String,
    pub version: String,
    pub channel_url: String,
}

/// A node's OS update state, as it reports it in `/v1/version`.
///
/// Only [`Idle`](Self::Idle) means "nothing in progress, nothing failed".
/// Whoever reads a node's answer must not turn a state it can't decode
/// into the default: [`update_from_answer`] reads it as
/// [`Unknown`](Self::Unknown), which is never idle and never done (#3492).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OsUpdateState {
    /// Nothing in progress.
    #[default]
    Idle,
    /// Downloading, checking and writing `target` into the spare slot.
    Staging { target: String },
    /// Staged; rebooting into `target`.
    Rebooting { target: String },
    /// The last update to `target` failed.
    Failed { target: String, reason: String },
    /// The node's saved state (`file`) is there and it can't read it, for
    /// `reason`: it can't tell an update that worked from a fallback, and
    /// takes no update until someone has looked. The file is left as it is.
    Unreadable { file: String, reason: String },
    /// A state this binary doesn't know, as a later release's node might
    /// report. Only a reader holds it; no node saves or reports it.
    #[serde(other)]
    Unknown,
}

impl OsUpdateState {
    /// Why `node` in this state can't be counted as idle or as updated,
    /// in words that follow the node's name; `None` for the states a
    /// rollout knows how to read.
    pub fn needs_attention(&self, node: &str) -> Option<String> {
        match self {
            OsUpdateState::Unreadable { file, reason } => Some(format!(
                "can't read its saved OS update state ({file}: {reason}), so it can't tell \
                 an update from a fallback; `relish os set-aside --node {node}` moves the \
                 file aside, then `relish os resume`"
            )),
            OsUpdateState::Unknown => Some(
                "reports an OS update state this version doesn't know, so it isn't counted \
                 as idle or as updated"
                    .to_string(),
            ),
            OsUpdateState::Idle
            | OsUpdateState::Staging { .. }
            | OsUpdateState::Rebooting { .. }
            | OsUpdateState::Failed { .. } => None,
        }
    }
}

/// Read the `os_update` of a node's `/v1/version` answer.
///
/// A node that isn't an appliance leaves the field out, and that is idle.
/// A value that is there and doesn't decode (a state name from a later
/// release, or a known one in another shape) is [`OsUpdateState::Unknown`],
/// never the default: an answer nobody could read must not read as good.
pub fn update_from_answer(value: &serde_json::Value) -> OsUpdateState {
    if value.is_null() {
        return OsUpdateState::Idle;
    }
    serde_json::from_value(value.clone()).unwrap_or(OsUpdateState::Unknown)
}

/// [`update_from_answer`] for a struct field: `#[serde(default,
/// deserialize_with = "...")]`.
pub fn deserialize_update<'de, D>(deserializer: D) -> Result<OsUpdateState, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(update_from_answer(&value))
}

/// What the leader learns by polling a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsProbe {
    /// `None` on a node that isn't an appliance.
    pub os_version: Option<String>,
    pub healthy: bool,
    pub update: OsUpdateState,
    /// The node runs a counted boot that isn't blessed yet: it can still
    /// fail its boot check and fall back (`os_trial` in `/v1/version`).
    pub trial: bool,
}

/// The leader's view of each tick, from outside the rollout record.
#[derive(Debug, Clone)]
pub struct RolloutContext {
    /// Whether the council can spare a voter right now.
    pub quorum_ok: bool,
    /// Each drained node's drain, as `relish drain status` reads it: from
    /// the council's record and the node's own fresh report.
    pub drains: BTreeMap<String, DrainStatus>,
    /// For a drain awaiting its node's answers, which one is missing, so
    /// the pause names the right thing to look at.
    pub missing: BTreeMap<String, MissingAnswer>,
    /// How many nodes gossip lists as members now. With one, a drain has
    /// nowhere to move anything.
    pub live_nodes: usize,
    /// Unix seconds.
    pub now: u64,
}

/// How the leader reaches nodes: real HTTP, or a mock in tests.
pub trait OsControl {
    fn probe(&self, address: &str) -> impl Future<Output = Option<OsProbe>> + Send;
    fn direct_stage(
        &self,
        address: &str,
        directive: &OsDirective,
    ) -> impl Future<Output = Result<(), DirectiveError>> + Send;
}

/// Advance the rollout by at most one node transition.
pub async fn step<C: OsControl>(
    mut rollout: OsRollout,
    control: &C,
    context: &RolloutContext,
) -> OsRollout {
    if rollout.phase != OsRolloutPhase::Running {
        return rollout;
    }
    let Some(index) = rollout
        .nodes
        .iter()
        .position(|node| !matches!(node.phase, OsNodePhase::Done | OsNodePhase::Skipped))
    else {
        rollout.phase = OsRolloutPhase::Completed;
        let message = format!(
            "OS rollout {} complete: every node is on {}",
            rollout.rollout_id, rollout.target
        );
        rollout.record(context.now, None, OsRolloutChange::Completed, message);
        return rollout;
    };
    let directive = OsDirective {
        rollout_id: rollout.rollout_id.clone(),
        version: rollout.target.clone(),
        channel_url: rollout.channel_url.clone(),
    };
    let target = rollout.target.clone();
    let alone = context.live_nodes <= 1;
    let node = &mut rollout.nodes[index];
    let before = node.phase.clone();
    // Entering Updating clears `skip_drain` (#3197), so the step's message
    // reads the flag as it was when the node left Draining.
    let skipped_drain = node.skip_drain;
    let mut rebooting = None;
    let failure = match node.phase.clone() {
        OsNodePhase::Pending => {
            if node.council && !context.quorum_ok {
                None
            } else if let Some(reason) = control
                .probe(&node.address)
                .await
                .and_then(|probe| probe.update.needs_attention(&node.node_id))
            {
                // Asked before the drain: a node that can't say where its
                // last update stands isn't drained for one it would refuse.
                // An unknown state pauses here at once, while an updating
                // node in one is given the whole update time (see
                // `watch`). Nothing has happened to a pending node
                // yet, so pausing costs a `relish os resume`; an updating
                // one has been drained and told to stage already.
                Some(reason)
            } else {
                enter(node, OsNodePhase::Draining, context.now);
                None
            }
        }
        OsNodePhase::Draining => {
            // A lone node has nowhere to move anything to, and the operator
            // may tell a stalled one not to wait: its work rides the
            // reboot, as it did before drains.
            let left = if alone || node.skip_drain {
                Vec::new()
            } else {
                left_on(
                    &node.node_id,
                    context.drains.get(&node.node_id),
                    context.missing.get(&node.node_id).copied(),
                )
            };
            let waited = context.now.saturating_sub(node.since);
            if !left.is_empty() {
                if waited >= DRAIN_TIMEOUT.as_secs() {
                    let reason = format!(
                        "{}: its drain didn't finish in {} minutes: {}; it stays cordoned \
                         and its drain carries on (relish drain status {}), then relish os resume",
                        node.node_id,
                        DRAIN_TIMEOUT.as_secs() / 60,
                        left.join(", "),
                        node.node_id,
                    );
                    enter(
                        node,
                        OsNodePhase::DrainStalled {
                            reason: reason.clone(),
                        },
                        context.now,
                    );
                    let node_id = node.node_id.clone();
                    rollout.record(
                        context.now,
                        Some(&node_id),
                        OsRolloutChange::Paused,
                        paused_message(&reason),
                    );
                    rollout.phase = OsRolloutPhase::Paused { reason };
                    return rollout;
                }
                // TODO(#657): a cold move that ends in recovery-required
                // pauses the rollout here at once, naming the workload.
                None
            } else if node.council && !context.quorum_ok {
                // A voter dropped out while this one drained: hold it
                // cordoned until the council can spare it again.
                None
            } else {
                direct(node, control, &directive, context.now).await
            }
        }
        OsNodePhase::Updating => {
            let watched = watch(node, control, &target, context.now).await;
            rebooting = watched.rebooting;
            watched.failure
        }
        OsNodePhase::Failed { reason } | OsNodePhase::DrainStalled { reason } => Some(reason),
        OsNodePhase::Done | OsNodePhase::Skipped => None,
    };
    let node = &rollout.nodes[index];
    let node_id = node.node_id.clone();
    let entered = (node.phase != before).then(|| match node.phase {
        OsNodePhase::Draining => Some((
            OsRolloutChange::Draining,
            format!("draining {node_id} before updating it to {target}"),
        )),
        OsNodePhase::Updating => Some((
            OsRolloutChange::Updating,
            updating_message(&node_id, &target, skipped_drain, alone),
        )),
        OsNodePhase::Done => Some((
            OsRolloutChange::Back,
            format!("{node_id} is back on {target} and healthy; the rollout uncordons it"),
        )),
        _ => None,
    });
    if let Some((change, message)) = entered.flatten() {
        rollout.record(context.now, Some(&node_id), change, message);
    }
    if let Some(message) = rebooting
        && !rollout.reboot_recorded(&node_id, rollout.nodes[index].since)
    {
        rollout.record(
            context.now,
            Some(&node_id),
            OsRolloutChange::Rebooting,
            message,
        );
    }
    if let Some(reason) = failure {
        let node = &mut rollout.nodes[index];
        let reason = format!("{}: {reason}", node.node_id);
        enter(
            node,
            OsNodePhase::Failed {
                reason: reason.clone(),
            },
            context.now,
        );
        rollout.record(
            context.now,
            Some(&node_id),
            OsRolloutChange::Paused,
            paused_message(&reason),
        );
        rollout.phase = OsRolloutPhase::Paused { reason };
    }
    rollout
}

/// What a pause step says: the reason, and the two ways on.
fn paused_message(reason: &str) -> String {
    format!("paused: {reason}; relish os resume or relish os abort")
}

/// What the step that sends a node its update says, by why it may go.
fn updating_message(node: &str, target: &str, skip_drain: bool, alone: bool) -> String {
    if skip_drain {
        format!(
            "{node}: told to update to {target} without waiting on its drain (--skip-drain); \
             what's still on it rides the reboot"
        )
    } else if alone {
        format!(
            "{node} is the only node, so its work has nowhere to go; told to update to \
             {target}, it stages the update and reboots"
        )
    } else {
        format!("{node} is drained; told to update to {target}, it stages the update and reboots")
    }
}

/// What a node's drain still waits for before the node may reboot, in
/// words; empty once it may.
///
/// Replicas still moving, replicas no other node can take (#3218: they
/// wait until the drain's timeout, as they did when they read as moving,
/// and then the rollout pauses), replicas the node still reports stopping,
/// job work it holds, job chunks it still runs (#3098), and a missing fresh
/// report all wait. What's blocked
/// doesn't: it keeps its data on the node (a managed volume, a host path)
/// and stays there through the reboot, as it did before drains (#2120).
/// Until cold moves (#657) that's every volume app. A daemon set's copy
/// stays too.
fn left_on(
    node_id: &str,
    drain: Option<&DrainStatus>,
    missing: Option<MissingAnswer>,
) -> Vec<String> {
    let Some(drain) = drain else {
        return vec![format!("no drain on {node_id} to read yet")];
    };
    let mut left: Vec<String> = drain
        .moving
        .iter()
        .map(|w| format!("{} replica {} still moving", w.app, w.ordinal))
        .collect();
    left.extend(drain.waiting.iter().map(|w| {
        format!(
            "{} replica {} waits for a node that can take its replacement",
            w.app, w.ordinal
        )
    }));
    left.extend(
        drain
            .stopping
            .iter()
            .map(|w| format!("{} replica {} still stopping", w.app, w.ordinal)),
    );
    left.extend(drain.jobs.iter().map(|held| {
        format!(
            "{} chunk{} of run {}{}",
            held.chunks,
            if held.chunks == 1 { "" } else { "s" },
            held.batch_id,
            held.job
                .as_deref()
                .map(|job| format!(" ({job})"))
                .unwrap_or_default()
        )
    }));
    left.extend(drain.job_chunks_running.iter().map(|run| {
        format!(
            "{} chunk{} of run {}{} still running",
            run.chunks,
            if run.chunks == 1 { "" } else { "s" },
            run.batch_id,
            run.job
                .as_deref()
                .map(|job| format!(" ({job})"))
                .unwrap_or_default()
        )
    }));
    if drain.awaiting_report {
        left.push(match missing {
            Some(MissingAnswer::Report) => format!("no fresh report from {node_id}"),
            Some(MissingAnswer::TaskSync) => format!(
                "no answer from {node_id} to the task-array leader's sync, which counts \
                 the job chunks it still runs"
            ),
            Some(MissingAnswer::Both) | None => {
                format!("no fresh report or task-array sync answer from {node_id}")
            }
        });
    }
    left
}

fn enter(node: &mut OsNodeRecord, phase: OsNodePhase, now: u64) {
    // `--skip-drain` was for the drain the node is in, not its next (#3197).
    if phase != OsNodePhase::Draining {
        node.skip_drain = false;
    }
    node.phase = phase;
    node.since = now;
    node.retrying_since = None;
}

/// Send the stage directive. Returns why the node failed, if it did.
async fn direct<C: OsControl>(
    node: &mut OsNodeRecord,
    control: &C,
    directive: &OsDirective,
    now: u64,
) -> Option<String> {
    match control.direct_stage(&node.address, directive).await {
        Ok(()) => {
            enter(node, OsNodePhase::Updating, now);
            None
        }
        Err(DirectiveError::Refused(reason)) => Some(format!("refused the update: {reason}")),
        Err(DirectiveError::Transient(reason)) => {
            let first = *node.retrying_since.get_or_insert(now);
            (now.saturating_sub(first) >= DIRECTIVE_RETRY_WINDOW.as_secs())
                .then(|| format!("unreachable for the update: {reason}"))
        }
    }
}

/// What one poll of an updating node found.
struct Watched {
    /// Why the node failed, if it did.
    failure: Option<String>,
    /// What says it's rebooting, if anything does: its own answer, or no
    /// answer at all.
    rebooting: Option<String>,
}

/// Poll an updating node.
async fn watch<C: OsControl>(
    node: &mut OsNodeRecord,
    control: &C,
    target: &str,
    now: u64,
) -> Watched {
    let timed_out = now.saturating_sub(node.since) >= UPDATE_TIMEOUT.as_secs();
    let Some(probe) = control.probe(&node.address).await else {
        // Rebooting, most likely.
        return Watched {
            failure: timed_out
                .then(|| format!("not back after {} minutes", UPDATE_TIMEOUT.as_secs() / 60)),
            rebooting: Some(format!(
                "{} stopped answering after it was told to update: rebooting into {target}, \
                 most likely",
                node.node_id
            )),
        };
    };
    // A failure first: a target booted with no tries left runs, answers
    // and isn't on trial, and has still failed (#2581).
    if let OsUpdateState::Failed {
        target: failed,
        reason,
    } = &probe.update
        && failed == target
    {
        return Watched {
            failure: Some(reason.clone()),
            rebooting: None,
        };
    }
    // A node that can't read its saved state stays that way until someone
    // has looked: it fails now, whatever version it runs (#3492).
    if matches!(&probe.update, OsUpdateState::Unreadable { .. }) {
        return Watched {
            failure: probe.update.needs_attention(&node.node_id),
            rebooting: None,
        };
    }
    // A state this leader doesn't know may be a later release's step on
    // the way: not a failure yet, and never done. The node was told to
    // update and is most likely doing it, under a Bun newer than this
    // leader's. Failing at once would pause every rollout an older leader
    // runs, at its first node, for a step that is going well; so it gets
    // the update's time, and fails with the others when that runs out.
    let unknown = probe.update == OsUpdateState::Unknown;
    let rebooting =
        matches!(&probe.update, OsUpdateState::Rebooting { target: into } if into == target)
            .then(|| format!("{} staged {target} and is rebooting into it", node.node_id));
    // Done only once the boot is blessed: a trial boot can still fail its
    // boot check and fall back, and the leader polls only nodes that are
    // updating.
    if probe.os_version.as_deref() == Some(target) && probe.healthy && !probe.trial && !unknown {
        enter(node, OsNodePhase::Done, now);
        return Watched {
            failure: None,
            rebooting: None,
        };
    }
    Watched {
        failure: timed_out.then(|| {
            if unknown {
                format!(
                    "still reports an OS update state this version doesn't know after {} \
                     minutes, on {}",
                    UPDATE_TIMEOUT.as_secs() / 60,
                    probe.os_version.as_deref().unwrap_or("an unknown version"),
                )
            } else {
                format!(
                    "still on {} after {} minutes",
                    probe.os_version.as_deref().unwrap_or("an unknown version"),
                    UPDATE_TIMEOUT.as_secs() / 60
                )
            }
        }),
        rebooting,
    }
}

/// Order the nodes for a rollout: workers, then council members, then the
/// leader. Nodes already on `target` are skipped.
pub fn plan(
    rollout_id: &str,
    target: &str,
    channel_url: &str,
    leader: &str,
    nodes: Vec<(String, String, bool, String)>,
    now: u64,
) -> OsRollout {
    let mut nodes: Vec<OsNodeRecord> = nodes
        .into_iter()
        .map(|(node_id, address, council, from_version)| OsNodeRecord {
            // Skipped here, and never probed after: a node on the target
            // needs no update, so what its saved state says changes
            // nothing for this rollout, even if it can't be read. That is
            // fine for 1.0: `relish wtf` and `relish os list` show an
            // unreadable state on any node, skipped or not.
            phase: if from_version == target {
                OsNodePhase::Skipped
            } else {
                OsNodePhase::Pending
            },
            node_id,
            address,
            council,
            from_version,
            since: now,
            retrying_since: None,
            skip_drain: false,
        })
        .collect();
    nodes.sort_by_key(|node| (node.node_id == leader, node.council, node.node_id.clone()));
    let skipped = nodes
        .iter()
        .filter(|node| node.phase == OsNodePhase::Skipped)
        .count();
    let message = format!(
        "OS rollout {rollout_id} to {target} started: {} node{} to update, {skipped} already on it",
        nodes.len() - skipped,
        if nodes.len() - skipped == 1 { "" } else { "s" },
    );
    let mut rollout = OsRollout {
        rollout_id: rollout_id.to_string(),
        target: target.to_string(),
        channel_url: channel_url.to_string(),
        phase: OsRolloutPhase::Running,
        nodes,
        steps: Vec::new(),
    };
    rollout.record(now, None, OsRolloutChange::Started, message);
    rollout
}

/// Resume a paused rollout under a new id: failed nodes start again from
/// the beginning, and a stalled drain goes on with a fresh timeout.
///
/// `skip_drain` names a node whose drain stalled that should reboot
/// without waiting on it any more: what still runs there goes down with
/// the node, as before drains. Any other node is refused, with the reason.
pub fn resume(
    mut rollout: OsRollout,
    now: u64,
    skip_drain: Option<&str>,
) -> Result<OsRollout, String> {
    if let Some(name) = skip_drain {
        let node = rollout
            .nodes
            .iter_mut()
            .find(|node| node.node_id == name)
            .ok_or_else(|| format!("{name} isn't in OS rollout {}", rollout.rollout_id))?;
        if !matches!(node.phase, OsNodePhase::DrainStalled { .. }) {
            return Err(format!(
                "{name}'s drain hasn't stalled, so there's no drain to skip"
            ));
        }
        node.skip_drain = true;
    }
    rollout.rollout_id = format!("{}-retry", rollout.rollout_id);
    rollout.phase = OsRolloutPhase::Running;
    for node in &mut rollout.nodes {
        match node.phase {
            OsNodePhase::Failed { .. } => enter(node, OsNodePhase::Pending, now),
            OsNodePhase::DrainStalled { .. } => enter(node, OsNodePhase::Draining, now),
            _ => {}
        }
    }
    let mut message = format!("resumed as {}", rollout.rollout_id);
    if let Some(name) = skip_drain {
        message.push_str(&format!(
            "; {name} reboots without waiting on its drain (--skip-drain)"
        ));
    }
    rollout.record(now, None, OsRolloutChange::Resumed, message);
    Ok(rollout)
}

/// [`OsControl`] over each node's bun API.
#[derive(Clone)]
pub struct HttpOsControl {
    http: crate::cluster::ClusterHttp,
    /// The cluster's service token, so nodes accept the leader as the
    /// system principal.
    service_token: Option<String>,
}

impl HttpOsControl {
    pub fn new(http: crate::cluster::ClusterHttp, service_token: Option<String>) -> Self {
        Self {
            http,
            service_token,
        }
    }
}

/// Read a node's OS version and update state from its `/v1/version`.
pub fn probe_from_version(value: &serde_json::Value, healthy: bool) -> OsProbe {
    OsProbe {
        os_version: value["os_version"].as_str().map(str::to_string),
        healthy,
        update: update_from_answer(&value["os_update"]),
        trial: value["os_trial"].as_bool().unwrap_or(false),
    }
}

impl OsControl for HttpOsControl {
    async fn probe(&self, address: &str) -> Option<OsProbe> {
        let client = self.http.client();
        let value: serde_json::Value = client
            .get(self.http.url(address, "/v1/version"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;
        let healthy = matches!(
            client
                .get(self.http.url(address, "/v1/health"))
                .timeout(Duration::from_secs(10))
                .send()
                .await,
            Ok(response) if response.status().is_success()
        );
        Some(probe_from_version(&value, healthy))
    }

    async fn direct_stage(
        &self,
        address: &str,
        directive: &OsDirective,
    ) -> Result<(), DirectiveError> {
        let mut request = self
            .http
            .client()
            .post(self.http.url(address, "/v1/os/stage"))
            .timeout(Duration::from_secs(30))
            .json(directive);
        if let Some(token) = &self.service_token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| DirectiveError::Transient(e.to_string()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let reason = format!("{status}: {}", response.text().await.unwrap_or_default());
        if crate::upgrade::is_transient_status(status) {
            Err(DirectiveError::Transient(reason))
        } else {
            Err(DirectiveError::Refused(reason))
        }
    }
}

/// What the leader knows about a node the rollout holds, beyond the
/// reports: its live job chunks by run (`None` until it answers the
/// task-array leader's sync) and whether it has gone.
#[derive(Debug, Clone)]
pub struct HeldNode {
    pub job_chunks: Option<BTreeMap<u64, u64>>,
    pub presence: crate::cluster::drain::NodePresence,
}

/// Which of a held node's answers the leader lacks: its fresh report, its
/// answer to the task-array leader's sync (the job chunks it runs), or
/// both. Either missing leaves its drain awaiting its report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingAnswer {
    Report,
    TaskSync,
    Both,
}

/// For each node in `held` that hasn't gone, the answer the leader still
/// lacks from it, if any (the review of #3106).
pub fn missing_answers(
    aggregated: &crate::reporting::aggregator::AggregatedState,
    held: &BTreeMap<String, HeldNode>,
) -> BTreeMap<String, MissingAnswer> {
    held.iter()
        .filter(|(_, known)| known.presence == crate::cluster::drain::NodePresence::Present)
        .filter_map(|(node, known)| {
            let node_id = crate::meat::NodeId::new(node);
            let reported = aggregated.report_is_fresh(&node_id);
            let synced = known.job_chunks.is_some();
            let missing = match (reported, synced) {
                (true, true) => return None,
                (false, true) => MissingAnswer::Report,
                (true, false) => MissingAnswer::TaskSync,
                (false, false) => MissingAnswer::Both,
            };
            Some((node.clone(), missing))
        })
        .collect()
}

/// Each drained node's drain, as `relish drain status` reads it: the
/// council's record checked against what the node runs, by its own fresh
/// report and what `held` says of it. Built with the same
/// [`crate::cluster::drain::node_activity`] the drain API uses, so the two
/// reads can't diverge. Read for every node the rollout holds.
pub fn drains(
    desired: &crate::council::types::DesiredState,
    rollout: &OsRollout,
    aggregated: &crate::reporting::aggregator::AggregatedState,
    held: &BTreeMap<String, HeldNode>,
    now: u64,
) -> BTreeMap<String, DrainStatus> {
    rollout
        .cordoned_nodes()
        .into_keys()
        .filter_map(|node| {
            let known = held.get(&node);
            let activity = crate::cluster::drain::node_activity(
                aggregated,
                &crate::meat::NodeId::new(&node),
                known.and_then(|known| known.job_chunks.clone()),
                known.map_or(crate::cluster::drain::NodePresence::Present, |known| {
                    known.presence
                }),
            );
            let status = crate::cluster::drain::status(desired, &node, now, activity)?;
            Some((node, status))
        })
        .collect()
}

/// What the rollout loop reads besides the council: gossip's membership
/// (for quorum and the one-node rule), the leader's aggregated reports,
/// the task-array leader's live job-chunk counts and the API's roster of
/// known members (whether a node has gone). The drain API reads the same.
pub struct LeaderViews {
    pub membership_rx:
        tokio::sync::watch::Receiver<Vec<crate::mustard::membership::MembershipSnapshot>>,
    pub aggregated_rx: tokio::sync::watch::Receiver<crate::reporting::aggregator::AggregatedState>,
    pub task_arrays: std::sync::Arc<crate::bun::task_array_leader::TaskArrayService>,
    pub known_members: crate::bun::api::KnownMembers,
}

/// The leader's rollout loop: dormant unless this node leads and a rollout
/// is running. Each tick runs [`step`] and writes the result to Raft if it
/// changed; a finished rollout is archived. Like the bun upgrade
/// orchestrator, a leader change just moves which node runs the loop.
pub async fn run_rollout<C: OsControl>(
    council: std::sync::Arc<crate::council::CouncilNode>,
    control: C,
    self_node_id: String,
    views: LeaderViews,
    cancel: tokio_util::sync::CancellationToken,
) {
    let LeaderViews {
        membership_rx,
        aggregated_rx,
        task_arrays,
        known_members,
    } = views;
    use crate::council::types::RaftRequest;

    let self_raft_id = crate::cluster::identity::raft_id_from_name(&self_node_id);
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        if !council.is_leader().await {
            continue;
        }
        let desired = council.desired_state().await;
        let Some(rollout) = desired.os_rollout.clone() else {
            continue;
        };
        if rollout.phase.is_terminal() {
            // Normally cleared by whoever ended it; this covers a leader
            // that stopped in between.
            let _ = council
                .write(RaftRequest::OsRolloutClear {
                    rollout_id: rollout.rollout_id.clone(),
                })
                .await;
            continue;
        }
        if rollout.phase != OsRolloutPhase::Running {
            continue;
        }
        // Copy the membership out before `count_live_voters` borrows the
        // council's metrics: two watch borrows held at once can deadlock
        // (#1273, #1433).
        let membership = membership_rx.borrow().clone();
        let (configured, live) =
            crate::upgrade::orchestrator::count_live_voters(&council, &membership, self_raft_id);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        // This node counts whether or not gossip lists itself.
        let members: BTreeSet<String> = membership
            .iter()
            .filter(|member| {
                matches!(
                    member.state,
                    crate::mustard::state::NodeState::Alive
                        | crate::mustard::state::NodeState::Suspect
                )
            })
            .map(|member| member.node_id.0.clone())
            .chain(std::iter::once(self_node_id.clone()))
            .collect();
        // The leader's live job-chunk count for each node it holds, and
        // whether it has gone (#3098): a node still stopping chunks taken
        // back from it isn't drained, and only one proven gone runs nothing.
        let mut held = BTreeMap::new();
        for node in rollout.cordoned_nodes().into_keys() {
            // Both asked before the reports' borrow below, which never
            // spans an await.
            let node_id = crate::meat::NodeId::new(&node);
            let presence = known_members.presence(&desired, &node_id).await;
            // Read live, right before the call: an answer heard in another
            // term isn't this leader's to vouch for (#3153).
            let term = council.current_term();
            let job_chunks = task_arrays.live_chunks_on(&node_id, term).await;
            held.insert(
                node,
                HeldNode {
                    job_chunks,
                    presence,
                },
            );
        }
        // Read in one statement, with no other watch borrow held and
        // nothing awaited: two borrows at once can deadlock (#1273).
        let (drains, missing) = {
            let reports = aggregated_rx.borrow();
            (
                drains(&desired, &rollout, &reports, &held, now),
                missing_answers(&reports, &held),
            )
        };
        let context = RolloutContext {
            quorum_ok: crate::upgrade::orchestrator::live_quorum_headroom_ok(configured, live),
            drains,
            missing,
            live_nodes: members.len(),
            now,
        };
        let next = step(rollout.clone(), &control, &context).await;
        if next == rollout {
            continue;
        }
        match &next.phase {
            OsRolloutPhase::Completed => {
                crate::diag_stdout!(
                    "bun: OS rollout {} to {} complete",
                    next.rollout_id,
                    next.target
                )
            }
            OsRolloutPhase::Paused { reason } => {
                crate::diag!("bun: OS rollout {} paused: {reason}", next.rollout_id)
            }
            _ => {}
        }
        let finished = next.phase.is_terminal();
        let rollout_id = next.rollout_id.clone();
        match council
            .write(RaftRequest::OsRolloutUpdate {
                rollout: Box::new(next),
            })
            .await
        {
            // Aborted (or resumed under a new id) while this step ran.
            Ok(crate::council::CouncilResponse::Refused { reason }) => {
                crate::diag!("bun: OS rollout {rollout_id}: dropping this step: {reason}");
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                crate::diag!("bun: OS rollout {rollout_id}: recording progress: {error}");
                continue;
            }
        }
        if finished {
            let _ = council
                .write(RaftRequest::OsRolloutClear { rollout_id })
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::drain::{BlockedWorkload, Blocker, DrainPhase, DrainWorkload, HeldJobWork};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;

    /// A fleet whose nodes answer from a table, recording directives.
    #[derive(Default)]
    struct Fleet {
        probes: Mutex<HashMap<String, Option<OsProbe>>>,
        refusals: Mutex<HashMap<String, DirectiveError>>,
        directed: Mutex<Vec<String>>,
    }

    impl Fleet {
        fn answers(&self, address: &str, probe: Option<OsProbe>) {
            self.probes
                .lock()
                .unwrap()
                .insert(address.to_string(), probe);
        }
    }

    impl OsControl for Fleet {
        async fn probe(&self, address: &str) -> Option<OsProbe> {
            self.probes.lock().unwrap().get(address).cloned().flatten()
        }

        async fn direct_stage(
            &self,
            address: &str,
            _directive: &OsDirective,
        ) -> Result<(), DirectiveError> {
            if let Some(error) = self.refusals.lock().unwrap().get(address) {
                return Err(error.clone());
            }
            self.directed.lock().unwrap().push(address.to_string());
            Ok(())
        }
    }

    fn on(version: &str) -> Option<OsProbe> {
        Some(OsProbe {
            os_version: Some(version.into()),
            healthy: true,
            update: OsUpdateState::Idle,
            trial: false,
        })
    }

    fn three_nodes() -> OsRollout {
        plan(
            "r1",
            "2026.42.0",
            "https://example/os-channel.json",
            "n1",
            vec![
                (
                    "n1".into(),
                    "10.0.0.1:9117".into(),
                    true,
                    "2026.41.0".into(),
                ),
                (
                    "n2".into(),
                    "10.0.0.2:9117".into(),
                    true,
                    "2026.41.0".into(),
                ),
                (
                    "w1".into(),
                    "10.0.0.3:9117".into(),
                    false,
                    "2026.41.0".into(),
                ),
                (
                    "w2".into(),
                    "10.0.0.4:9117".into(),
                    false,
                    "2026.42.0".into(),
                ),
            ],
            0,
        )
    }

    fn context(now: u64) -> RolloutContext {
        RolloutContext {
            quorum_ok: true,
            drains: BTreeMap::new(),
            missing: BTreeMap::new(),
            live_nodes: 3,
            now,
        }
    }

    /// `node`'s drain as the leader reads it, with nothing left.
    fn drained(node: &str) -> DrainStatus {
        DrainStatus {
            node: node.into(),
            phase: DrainPhase::Drained,
            set_by: crate::cluster::cordon::os_rollout_setter("r1"),
            owner: crate::cluster::drain::DrainOwner::OsRollout {
                rollout_id: "r1".into(),
            },
            rollout_hold: Some(RolloutHold::Draining { waits: true }),
            started_at_unix_secs: 0,
            deadline_unix_secs: DRAIN_TIMEOUT.as_secs(),
            force: false,
            moving: Vec::new(),
            waiting: Vec::new(),
            blocked: Vec::new(),
            stopped: Vec::new(),
            stays: Vec::new(),
            jobs: Vec::new(),
            stopping: Vec::new(),
            job_chunks_running: Vec::new(),
            awaiting_report: false,
            move_volumes: false,
            moving_cold: Vec::new(),
            released: Vec::new(),
        }
    }

    fn workload(app: &str, ordinal: u32) -> DrainWorkload {
        DrainWorkload {
            app: crate::meat::types::AppId::new(app, "default"),
            ordinal,
        }
    }

    /// A context in which `node`'s drain is `status`.
    fn draining(now: u64, status: DrainStatus) -> RolloutContext {
        let mut context = context(now);
        context.drains.insert(status.node.clone(), status);
        context
    }

    fn phases(rollout: &OsRollout) -> Vec<(&str, &OsNodePhase)> {
        rollout
            .nodes
            .iter()
            .map(|n| (n.node_id.as_str(), &n.phase))
            .collect()
    }

    #[test]
    fn workers_go_first_the_leader_last_and_nodes_on_target_are_skipped() {
        let rollout = three_nodes();
        let order: Vec<_> = rollout.nodes.iter().map(|n| n.node_id.as_str()).collect();
        assert_eq!(order, ["w1", "w2", "n2", "n1"]);
        assert_eq!(rollout.nodes[1].phase, OsNodePhase::Skipped);
    }

    #[tokio::test]
    async fn each_node_drains_updates_and_comes_back_before_the_next() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout = step(rollout, &fleet, &context(0)).await;
        assert_eq!(phases(&rollout)[0], ("w1", &OsNodePhase::Draining));
        assert!(rollout.is_node_cordoned("w1"));

        // Workloads still on it: wait.
        let mut busy = drained("w1");
        busy.moving.push(workload("web", 0));
        rollout = step(rollout, &fleet, &draining(10, busy)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Draining);

        rollout = step(rollout, &fleet, &draining(20, drained("w1"))).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Updating);
        assert_eq!(*fleet.directed.lock().unwrap(), ["10.0.0.3:9117"]);

        // Rebooting: unreachable, then still on the old version.
        rollout = step(rollout, &fleet, &context(30)).await;
        fleet.answers("10.0.0.3:9117", on("2026.41.0"));
        rollout = step(rollout, &fleet, &context(40)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Updating);
        assert_eq!(phases(&rollout)[2].1, &OsNodePhase::Pending, "n2 waits");

        fleet.answers("10.0.0.3:9117", on("2026.42.0"));
        rollout = step(rollout, &fleet, &context(50)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Done);
        assert!(!rollout.is_node_cordoned("w1"));

        // w2 is skipped; n2 starts next.
        rollout = step(rollout, &fleet, &context(60)).await;
        assert_eq!(phases(&rollout)[2], ("n2", &OsNodePhase::Draining));
    }

    #[tokio::test]
    async fn a_voter_waits_while_the_council_cant_spare_it() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Done;
        let mut pending = context(0);
        pending.quorum_ok = false;
        rollout = step(rollout, &fleet, &pending).await;
        assert_eq!(rollout.nodes[2].phase, OsNodePhase::Pending);
        rollout = step(rollout, &fleet, &context(5)).await;
        assert_eq!(rollout.nodes[2].phase, OsNodePhase::Draining);
        // Quorum lost while it drained: it stays cordoned, undirected,
        // drained or not.
        let mut short = draining(10, drained("n2"));
        short.quorum_ok = false;
        rollout = step(rollout, &fleet, &short).await;
        assert_eq!(rollout.nodes[2].phase, OsNodePhase::Draining);
        assert!(fleet.directed.lock().unwrap().is_empty());
    }

    /// #661: the rollout reboots a node only once its drain has nothing
    /// left that moves, stops or is held: a replica still moving, one the
    /// node still reports stopping, job work it holds, or no fresh report
    /// to say so. Each one alone keeps the node draining.
    #[tokio::test]
    async fn a_node_reboots_only_once_its_drain_has_nothing_left() {
        let mut moving = drained("w1");
        moving.moving.push(workload("web", 0));
        let mut stopping = drained("w1");
        stopping.stopping.push(workload("web", 0));
        let mut jobs = drained("w1");
        jobs.jobs.push(HeldJobWork {
            batch_id: 7,
            job: Some("nightly".into()),
            chunks: 2,
            requeued: false,
        });
        let mut unreported = drained("w1");
        unreported.awaiting_report = true;
        // #3098: chunks taken back from the node that it's still stopping.
        let mut chunks = drained("w1");
        chunks.job_chunks_running = vec![crate::cluster::drain::RunningChunks {
            batch_id: 7,
            job: Some("nightly".into()),
            chunks: 2,
        }];
        for status in [moving, stopping, jobs, unreported, chunks] {
            let fleet = Fleet::default();
            let rollout = step(three_nodes(), &fleet, &context(0)).await;
            let rollout = step(rollout, &fleet, &draining(10, status.clone())).await;
            assert_eq!(rollout.nodes[0].phase, OsNodePhase::Draining, "{status:?}");
            assert!(fleet.directed.lock().unwrap().is_empty());
        }
    }

    /// #3218, the review of #3236 (H1): a replica no other node can take is
    /// listed as waiting, no longer as moving, and it keeps the node from
    /// rebooting just as it did when it read as moving. A rollout that
    /// ignored it would reboot the node with the replica still on it.
    #[tokio::test]
    async fn a_node_whose_drain_only_waits_on_a_replica_is_not_rebooted() {
        let mut waiting = drained("w1");
        waiting
            .waiting
            .push(crate::cluster::drain::WaitingWorkload {
                app: crate::meat::types::AppId::new("web", "default"),
                ordinal: 1,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch,
                required: vec!["zone=a".to_string()],
            });
        assert_eq!(
            left_on("w1", Some(&waiting), None),
            ["default/web replica 1 waits for a node that can take its replacement"]
        );
        let fleet = Fleet::default();
        let rollout = step(three_nodes(), &fleet, &context(0)).await;
        let rollout = step(rollout, &fleet, &draining(10, waiting.clone())).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Draining);
        assert!(fleet.directed.lock().unwrap().is_empty(), "not rebooted");
        // Past the drain's timeout it stalls, and the rollout pauses.
        let late = DRAIN_TIMEOUT.as_secs() + 60;
        let rollout = step(rollout, &fleet, &draining(late, waiting)).await;
        assert!(
            matches!(rollout.nodes[0].phase, OsNodePhase::DrainStalled { .. }),
            "{:?}",
            rollout.nodes[0].phase
        );
        assert!(
            fleet.directed.lock().unwrap().is_empty(),
            "still not rebooted"
        );
    }

    /// #3098 with #661: the rollout reads each drain with the leader's live
    /// job-chunk count, as the drain API does. A node the leader knows still
    /// runs chunks isn't drained, so it isn't told to update; one the
    /// leader hasn't heard from yet is awaiting its report; a node that has
    /// left runs nothing.
    #[tokio::test]
    async fn the_rollout_reads_each_drain_with_the_leaders_live_chunk_count() {
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Draining;
        let mut desired = crate::council::types::DesiredState::default();
        desired.drains.insert(
            "w1".into(),
            crate::cluster::drain::DrainRecord {
                set_by: crate::cluster::cordon::os_rollout_setter("r1"),
                owner: crate::cluster::drain::DrainOwner::OsRollout {
                    rollout_id: "r1".into(),
                },
                started_at_unix_secs: 0,
                timeout_secs: DRAIN_TIMEOUT.as_secs(),
                force: false,
                forced_stops: Vec::new(),
                move_volumes: false,
            },
        );
        let mut aggregated = crate::reporting::aggregator::AggregatedState::default();
        let w1 = crate::meat::NodeId::new("w1");
        aggregated.reports.insert(
            w1.clone(),
            crate::reporting::types::StateReport {
                has_buildah: false,
                node_id: w1.clone(),
                timestamp: std::time::SystemTime::now(),
                running_apps: vec![],
                cached_specs: vec![],
                rollouts: Vec::new(),
                resource_usage: Default::default(),
                event_log: vec![],
                job_reservations: Default::default(),
                capacity_refusals: Vec::new(),
            },
        );
        aggregated.receive_deadlines.insert(
            w1,
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        use crate::cluster::drain::NodePresence;
        let read = |job_chunks: Option<BTreeMap<u64, u64>>, presence: NodePresence| {
            let held = BTreeMap::from([(
                "w1".to_string(),
                HeldNode {
                    job_chunks,
                    presence,
                },
            )]);
            drains(&desired, &rollout, &aggregated, &held, 0)
                .remove("w1")
                .unwrap()
        };

        let running = read(Some(BTreeMap::from([(7, 2)])), NodePresence::Present);
        assert_eq!(running.job_chunks_running.len(), 1);
        assert_eq!(running.job_chunks_running[0].chunks, 2);
        let left = left_on("w1", Some(&running), None);
        assert!(
            left.contains(&"2 chunks of run 7 still running".to_string()),
            "{left:?}"
        );
        let fleet = Fleet::default();
        let stepped = step(rollout.clone(), &fleet, &draining(10, running)).await;
        assert_eq!(stepped.nodes[0].phase, OsNodePhase::Draining);
        assert!(
            fleet.directed.lock().unwrap().is_empty(),
            "not told to update"
        );

        let unanswered = read(None, NodePresence::Present);
        assert!(unanswered.awaiting_report, "no answer yet");
        // The review of #3106 round 4 (R4-2): the report is fresh, so the
        // reason names what is missing, the task sync's answer.
        let held = BTreeMap::from([(
            "w1".to_string(),
            HeldNode {
                job_chunks: None,
                presence: NodePresence::Present,
            },
        )]);
        let missing = missing_answers(&aggregated, &held);
        assert_eq!(missing.get("w1"), Some(&MissingAnswer::TaskSync));
        let left = left_on("w1", Some(&unanswered), missing.get("w1").copied());
        assert!(
            left.iter()
                .any(|why| why.contains("task-array leader's sync")),
            "{left:?}"
        );
        assert!(!left.iter().any(|why| why.contains("report")), "{left:?}");
        // No report and no answer: both named.
        let mut silent = held.clone();
        silent.insert(
            "w2".to_string(),
            HeldNode {
                job_chunks: Some(BTreeMap::new()),
                presence: NodePresence::Present,
            },
        );
        let missing = missing_answers(&aggregated, &silent);
        assert_eq!(missing.get("w2"), Some(&MissingAnswer::Report));
        assert!(!read(Some(BTreeMap::new()), NodePresence::Present).has_work_left());
        let gone = read(None, NodePresence::Gone);
        assert!(!gone.awaiting_report, "a node that left runs nothing");
    }

    /// #661, review of #3196: what a rollout is doing with a node it holds
    /// is in its record, not in the node's drain. A pause is latched there
    /// and outlives the work that caused it; a node told to update is
    /// updating however its drain reads; and `--skip-drain` is a flag on
    /// the node.
    #[test]
    fn the_hold_on_a_node_is_read_from_the_rollouts_record() {
        let nodes = ["w1", "w2"]
            .map(|node| {
                (
                    node.to_string(),
                    node.to_string(),
                    false,
                    "2026.41.0".into(),
                )
            })
            .to_vec();
        let mut rollout = plan("r1", "2026.42.0", "u", "n3", nodes, 0);
        assert_eq!(rollout.nodes[0].node_id, "w1");
        assert_eq!(rollout.hold_on("w1"), None, "pending");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        assert_eq!(
            rollout.hold_on("w1"),
            Some(RolloutHold::Draining { waits: true })
        );
        assert_eq!(rollout.hold_on("w2"), None);
        assert_eq!(rollout.hold_on("nobody"), None);
        rollout.nodes[0].skip_drain = true;
        assert_eq!(
            rollout.hold_on("w1"),
            Some(RolloutHold::Draining { waits: false })
        );
        rollout.nodes[0].phase = OsNodePhase::Updating;
        assert_eq!(rollout.hold_on("w1"), Some(RolloutHold::Updating));
        rollout.nodes[0].phase = OsNodePhase::DrainStalled { reason: "x".into() };
        assert_eq!(rollout.hold_on("w1"), None, "stalled, but running");
        rollout.phase = OsRolloutPhase::Paused { reason: "x".into() };
        assert_eq!(rollout.hold_on("w1"), Some(RolloutHold::Stalled));
        rollout.nodes[0].phase = OsNodePhase::Failed { reason: "x".into() };
        assert_eq!(
            rollout.hold_on("w1"),
            None,
            "a failed node takes work again"
        );
        // The whole table, written out: which pairs of rollout phase and
        // node phase hold the node, and how. Every other pair doesn't,
        // and the cordon follows the hold.
        use OsNodePhase as N;
        use OsRolloutPhase as R;
        let reason = || "x".to_string();
        let rollout_phases = [
            R::Running,
            R::Paused { reason: reason() },
            R::Completed,
            R::Aborted { reason: reason() },
        ];
        let node_phases = [
            N::Pending,
            N::Draining,
            N::DrainStalled { reason: reason() },
            N::Updating,
            N::Done,
            N::Skipped,
            N::Failed { reason: reason() },
        ];
        rollout.nodes[0].skip_drain = false;
        for rollout_phase in &rollout_phases {
            for node_phase in &node_phases {
                let expected = match (rollout_phase, node_phase) {
                    (R::Running, N::Draining) => Some(RolloutHold::Draining { waits: true }),
                    (R::Running, N::Updating) => Some(RolloutHold::Updating),
                    (R::Paused { .. }, N::DrainStalled { .. }) => Some(RolloutHold::Stalled),
                    (R::Running, N::Pending | N::DrainStalled { .. } | N::Done)
                    | (R::Running, N::Skipped | N::Failed { .. })
                    | (R::Paused { .. }, N::Pending | N::Draining | N::Updating | N::Done)
                    | (R::Paused { .. }, N::Skipped | N::Failed { .. })
                    | (R::Completed | R::Aborted { .. }, _) => None,
                };
                rollout.phase = rollout_phase.clone();
                rollout.nodes[0].phase = node_phase.clone();
                assert_eq!(rollout.hold_on("w1"), expected, "{rollout:?}");
                assert_eq!(
                    rollout.is_node_cordoned("w1"),
                    expected.is_some(),
                    "{rollout:?}"
                );
            }
        }
    }

    /// The council writes the drain record in the entry that starts the
    /// node's drain, so the leader may not see it on the next tick yet. No
    /// drain to read means the node isn't known to be empty: it waits.
    #[tokio::test]
    async fn a_node_whose_drain_the_leader_cant_read_yet_waits() {
        let fleet = Fleet::default();
        let rollout = step(three_nodes(), &fleet, &context(0)).await;
        let rollout = step(rollout, &fleet, &context(10)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Draining);
    }

    /// What can't move holds its data on the node (a managed volume, a host
    /// path). It stays there through the reboot, as before drains existed
    /// (#2120), so it doesn't hold the rollout. Until cold moves (#657),
    /// that's every volume app.
    #[tokio::test]
    async fn what_keeps_its_data_on_the_node_rides_the_reboot() {
        let fleet = Fleet::default();
        let mut status = drained("w1");
        status.phase = DrainPhase::Draining;
        status.blocked.push(BlockedWorkload {
            app: crate::meat::types::AppId::new("db", "default"),
            ordinal: 0,
            blocker: Blocker::ManagedVolume,
        });
        status.stays.push(workload("agent", 0));
        let rollout = step(three_nodes(), &fleet, &context(0)).await;
        let rollout = step(rollout, &fleet, &draining(10, status)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Updating);
    }

    /// #661, question 15: a drain that doesn't finish in time pauses the
    /// rollout, naming what's left, rather than rebooting the node under
    /// it. The node stays cordoned and its drain carries on; `relish os
    /// resume` gives it a fresh timeout.
    #[tokio::test]
    async fn a_drain_that_runs_out_of_time_pauses_the_rollout_and_keeps_the_node_cordoned() {
        let fleet = Fleet::default();
        let mut rollout = step(three_nodes(), &fleet, &context(0)).await;
        let mut busy = drained("w1");
        busy.phase = DrainPhase::TimedOut;
        busy.moving.push(workload("web", 2));
        busy.stopping.push(workload("api", 0));
        rollout = step(
            rollout,
            &fleet,
            &draining(DRAIN_TIMEOUT.as_secs() - 1, busy.clone()),
        )
        .await;
        assert_eq!(rollout.phase, OsRolloutPhase::Running);

        rollout = step(rollout, &fleet, &draining(DRAIN_TIMEOUT.as_secs(), busy)).await;
        let OsRolloutPhase::Paused { reason } = &rollout.phase else {
            panic!("{:?}", rollout.phase);
        };
        assert!(
            reason.starts_with("w1: its drain didn't finish in 30 minutes"),
            "{reason}"
        );
        assert!(
            reason.contains("default/web replica 2 still moving"),
            "{reason}"
        );
        assert!(
            reason.contains("default/api replica 0 still stopping"),
            "{reason}"
        );
        assert!(
            matches!(&rollout.nodes[0].phase, OsNodePhase::DrainStalled { .. }),
            "{:?}",
            rollout.nodes[0].phase
        );
        assert!(
            rollout.is_node_cordoned("w1"),
            "a stalled drain keeps the node cordoned"
        );
        assert!(!rollout.is_node_cordoned("n2"));
        assert!(
            fleet.directed.lock().unwrap().is_empty(),
            "nothing rebooted"
        );
        // Paused: nothing moves on.
        let again = step(
            rollout.clone(),
            &fleet,
            &context(DRAIN_TIMEOUT.as_secs() + 10),
        )
        .await;
        assert_eq!(again, rollout);

        let resumed = resume(rollout, 5000, None).unwrap();
        assert_eq!(resumed.nodes[0].phase, OsNodePhase::Draining);
        assert_eq!(resumed.nodes[0].since, 5000, "a fresh timeout");
        assert!(resumed.is_node_cordoned("w1"));
    }

    fn solo_rollout() -> OsRollout {
        plan(
            "r1",
            "2026.42.0",
            "https://example/os-channel.json",
            "solo",
            vec![(
                "solo".into(),
                "10.0.0.9:9117".into(),
                true,
                "2026.41.0".into(),
            )],
            0,
        )
    }

    /// A one-node cluster has nowhere to move anything, so its drain can't
    /// finish: the rollout reboots the node without waiting on it, as a
    /// rollout did before drains, rather than stall for half an hour and
    /// pause on a cluster that can never do better. "One node" is the live
    /// membership, not the rollout's list (the review of #3106): a node
    /// that joined after the rollout started is somewhere to move to.
    #[tokio::test]
    async fn a_lone_node_reboots_without_waiting_on_its_drain() {
        let mut stuck = drained("solo");
        stuck.moving.push(workload("web", 0));

        let fleet = Fleet::default();
        let mut alone = context(0);
        alone.live_nodes = 1;
        let rollout = step(solo_rollout(), &fleet, &alone).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Draining);
        let mut alone = draining(10, stuck.clone());
        alone.live_nodes = 1;
        let rollout = step(rollout, &fleet, &alone).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Updating);

        // Another node has joined since: the drain has somewhere to go.
        let mut joined = draining(10, stuck);
        joined.live_nodes = 2;
        let rollout = step(
            step(solo_rollout(), &fleet, &context(0)).await,
            &fleet,
            &joined,
        )
        .await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Draining);
    }

    /// The review of #3106 (L2): a drain that keeps stalling has an
    /// escape. `relish os resume --skip-drain NODE` reboots that node
    /// without waiting on its drain, for a stalled node only.
    #[tokio::test]
    async fn resume_can_skip_a_stalled_nodes_drain_and_only_a_stalled_ones() {
        let fleet = Fleet::default();
        let mut rollout = step(three_nodes(), &fleet, &context(0)).await;
        let mut busy = drained("w1");
        busy.moving.push(workload("web", 2));
        rollout = step(
            rollout,
            &fleet,
            &draining(DRAIN_TIMEOUT.as_secs(), busy.clone()),
        )
        .await;
        assert!(matches!(
            rollout.nodes[0].phase,
            OsNodePhase::DrainStalled { .. }
        ));

        assert!(
            resume(rollout.clone(), 5000, Some("n2")).is_err(),
            "n2 hasn't stalled"
        );
        assert!(resume(rollout.clone(), 5000, Some("nope")).is_err());
        let resumed = resume(rollout, 5000, Some("w1")).unwrap();
        assert!(resumed.nodes[0].skip_drain);
        let stepped = step(resumed, &fleet, &draining(5010, busy)).await;
        assert_eq!(stepped.nodes[0].phase, OsNodePhase::Updating);
        assert_eq!(*fleet.directed.lock().unwrap(), ["10.0.0.3:9117"]);
    }

    /// #3197: `--skip-drain` skips the drain that stalled, and no later
    /// one. The node's update then fails, a plain `relish os resume`
    /// retries it, and its new drain is waited for like any other.
    #[tokio::test]
    async fn a_skipped_drain_is_skipped_once_and_a_retried_node_drains_again() {
        let fleet = Fleet::default();
        let mut rollout = step(three_nodes(), &fleet, &context(0)).await;
        let mut busy = drained("w1");
        busy.moving.push(workload("web", 2));
        rollout = step(
            rollout,
            &fleet,
            &draining(DRAIN_TIMEOUT.as_secs(), busy.clone()),
        )
        .await;
        let resumed = resume(rollout, 5000, Some("w1")).unwrap();
        let updating = step(resumed, &fleet, &draining(5010, busy.clone())).await;
        assert_eq!(updating.nodes[0].phase, OsNodePhase::Updating);
        assert!(
            !updating.nodes[0].skip_drain,
            "the skip ends with the drain it was for"
        );

        // The node never comes back on the new version.
        let failed = step(updating, &fleet, &draining(5010 + 24 * 3600, busy.clone())).await;
        assert!(
            matches!(failed.nodes[0].phase, OsNodePhase::Failed { .. }),
            "{:?}",
            failed.nodes[0].phase
        );
        let later = 5020 + 24 * 3600;
        let retried = resume(failed, later, None).unwrap();
        let draining_again = step(retried, &fleet, &draining(later, busy.clone())).await;
        assert_eq!(draining_again.nodes[0].phase, OsNodePhase::Draining);
        assert_eq!(
            draining_again.hold_on("w1"),
            Some(RolloutHold::Draining { waits: true })
        );
        let waited = step(draining_again, &fleet, &draining(later + 10, busy)).await;
        assert_eq!(waited.nodes[0].phase, OsNodePhase::Draining);
        assert_eq!(fleet.directed.lock().unwrap().len(), 1, "directed once");
    }

    /// An abort ends the rollout's hold on every node, a stalled drain's
    /// too.
    #[test]
    fn an_aborted_rollout_cordons_nothing() {
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::DrainStalled {
            reason: "w1: its drain didn't finish".into(),
        };
        rollout.phase = OsRolloutPhase::Aborted {
            reason: "operator".into(),
        };
        assert!(rollout.cordoned_nodes().is_empty());
    }

    /// The nodes already on the target take the moved workloads first
    /// (#661): those done and those that started on it.
    #[test]
    fn the_updated_nodes_are_the_done_and_the_skipped_while_it_runs() {
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Done;
        assert_eq!(
            rollout.updated_nodes(),
            BTreeSet::from(["w1".to_string(), "w2".to_string()])
        );
        rollout.phase = OsRolloutPhase::Completed;
        assert!(rollout.updated_nodes().is_empty());
    }

    /// On its trial boot the node runs the target and is healthy, but the
    /// boot check can still fail and fall back. The leader waits for the
    /// blessing before it moves on, so it sees that fallback.
    #[tokio::test]
    async fn a_node_on_its_trial_boot_isnt_done_until_the_boot_is_blessed() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        let mut trial = on("2026.42.0");
        if let Some(probe) = &mut trial {
            probe.trial = true;
        }
        fleet.answers("10.0.0.3:9117", trial);
        rollout = step(rollout, &fleet, &context(100)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Updating);

        fleet.answers("10.0.0.3:9117", on("2026.42.0"));
        rollout = step(rollout, &fleet, &context(110)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Done);
    }

    #[test]
    fn the_probe_reads_the_trial_from_the_version_answer() {
        let value = serde_json::json!({"os_version": "2026.42.0", "os_trial": true});
        assert!(probe_from_version(&value, true).trial);
        assert!(!probe_from_version(&serde_json::json!({}), true).trial);
    }

    #[tokio::test]
    async fn a_fallback_reported_by_the_node_pauses_the_rollout() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        fleet.answers(
            "10.0.0.3:9117",
            Some(OsProbe {
                os_version: Some("2026.41.0".into()),
                healthy: true,
                update: OsUpdateState::Failed {
                    target: "2026.42.0".into(),
                    reason: "booted 2026.41.0 instead: 2026.42.0 failed its boot checks".into(),
                },
                trial: false,
            }),
        );
        rollout = step(rollout, &fleet, &context(100)).await;
        assert!(
            matches!(&rollout.phase, OsRolloutPhase::Paused { reason } if reason.starts_with("w1: booted 2026.41.0")),
            "{:?}",
            rollout.phase
        );
        assert!(
            !rollout.is_node_cordoned("w1"),
            "a paused rollout cordons nothing"
        );
        // Paused rollouts don't move.
        let again = step(rollout.clone(), &fleet, &context(200)).await;
        assert_eq!(again, rollout);

        let resumed = resume(rollout, 300, None).unwrap();
        assert_eq!(resumed.rollout_id, "r1-retry");
        assert_eq!(resumed.phase, OsRolloutPhase::Running);
        assert_eq!(resumed.nodes[0].phase, OsNodePhase::Pending);
    }

    /// Both versions bad: systemd-boot boots the target with no tries
    /// left, so the node runs it, bun answers and nothing's on trial, but
    /// the node reports the update failed (#2581). That pauses the rollout
    /// rather than counting the node done and sending the next one a version
    /// that failed every try.
    #[tokio::test]
    async fn a_target_running_out_of_tries_pauses_the_rollout() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        fleet.answers(
            "10.0.0.3:9117",
            Some(OsProbe {
                os_version: Some("2026.42.0".into()),
                healthy: true,
                update: OsUpdateState::Failed {
                    target: "2026.42.0".into(),
                    reason: "2026.42.0 failed its boot checks and is out of tries".into(),
                },
                trial: false,
            }),
        );
        rollout = step(rollout, &fleet, &context(100)).await;
        assert!(
            matches!(&rollout.nodes[0].phase, OsNodePhase::Failed { reason } if reason.contains("out of tries")),
            "{:?}",
            rollout.nodes[0].phase
        );
        assert!(
            matches!(&rollout.phase, OsRolloutPhase::Paused { .. }),
            "{:?}",
            rollout.phase
        );
    }

    /// A node saved `Failed` for the target, then booted it anyway: its
    /// reboot command timed out after sysupdate had put the target on the
    /// ESP, and a later reboot booted it, blessed. The rollout paused on
    /// the failure. Resumed, the node runs the target blessed and reports
    /// nothing failed, so the leader counts it done rather than pausing
    /// again on the stale reason.
    #[tokio::test]
    async fn a_resumed_node_running_its_failed_target_blessed_is_done() {
        use crate::os::slot::{OsSlot, SlotPaths};

        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        let stale = OsUpdateState::Failed {
            target: "2026.42.0".into(),
            reason: "rebooting: timed out after 120 s".into(),
        };
        fleet.answers(
            "10.0.0.3:9117",
            Some(OsProbe {
                os_version: Some("2026.41.0".into()),
                healthy: true,
                update: stale.clone(),
                trial: false,
            }),
        );
        rollout = step(rollout, &fleet, &context(100)).await;
        assert!(matches!(&rollout.phase, OsRolloutPhase::Paused { .. }));

        // The node boots the target, blessed (an uncounted boot), with the
        // stale failure saved.
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("os-update.json");
        std::fs::write(&state_file, crate::os::slot::encode(&stale).unwrap()).unwrap();
        let slot = OsSlot::new(
            SlotPaths {
                state_file,
                boot_count: dir.path().join("LoaderBootCountPath"),
                boot_complete: vec!["true".into()],
                ..SlotPaths::default()
            },
            "x86_64",
            Vec::new(),
            Some("2026.42.0".into()),
        );

        rollout = resume(rollout, 200, None).unwrap();
        rollout = step(rollout, &fleet, &context(210)).await;
        rollout = step(rollout, &fleet, &draining(220, drained("w1"))).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Updating);
        let directive = OsDirective {
            rollout_id: rollout.rollout_id.clone(),
            version: rollout.target.clone(),
            channel_url: rollout.channel_url.clone(),
        };
        assert_eq!(
            slot.begin(&directive).await.unwrap(),
            crate::os::slot::Begun::Running
        );
        fleet.answers(
            "10.0.0.3:9117",
            Some(OsProbe {
                os_version: slot.running().map(str::to_string),
                healthy: true,
                update: slot.state().await,
                trial: slot.on_trial().await,
            }),
        );
        rollout = step(rollout, &fleet, &context(230)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Done);
        assert_eq!(rollout.phase, OsRolloutPhase::Running);
    }

    /// A node refuses to stage an image whose bun speaks other cluster
    /// formats (#2566, `os::slot`). The rollout records that node as failed,
    /// pauses, and sends no other node the update.
    #[tokio::test]
    async fn a_node_refusing_the_images_formats_fails_and_pauses_the_rollout() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        let refusal = crate::os::format_refusal(
            "2026.42.0",
            Some(crate::compatibility::Compatibility {
                protocol: 61,
                state: 76,
            }),
            Some(crate::compatibility::Compatibility {
                protocol: 62,
                state: 77,
            }),
        )
        .unwrap();
        fleet.answers(
            "10.0.0.3:9117",
            Some(OsProbe {
                os_version: Some("2026.41.0".into()),
                healthy: true,
                update: OsUpdateState::Failed {
                    target: "2026.42.0".into(),
                    reason: refusal.clone(),
                },
                trial: false,
            }),
        );
        rollout = step(rollout, &fleet, &context(100)).await;
        assert_eq!(
            rollout.nodes[0].phase,
            OsNodePhase::Failed {
                reason: format!("w1: {refusal}")
            }
        );
        assert!(
            matches!(&rollout.phase, OsRolloutPhase::Paused { reason } if reason.contains("protocol 61 -> 62")),
            "{:?}",
            rollout.phase
        );
        let again = step(rollout.clone(), &fleet, &context(200)).await;
        assert_eq!(again, rollout);
        assert!(
            fleet.directed.lock().unwrap().is_empty(),
            "no other node was told to update"
        );
    }

    #[tokio::test]
    async fn a_node_that_never_comes_back_pauses_the_rollout() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        rollout = step(rollout, &fleet, &context(UPDATE_TIMEOUT.as_secs() - 1)).await;
        assert_eq!(rollout.phase, OsRolloutPhase::Running);
        rollout = step(rollout, &fleet, &context(UPDATE_TIMEOUT.as_secs())).await;
        assert!(matches!(rollout.phase, OsRolloutPhase::Paused { .. }));
    }

    #[tokio::test]
    async fn a_refusal_pauses_at_once_and_unreachability_after_a_while() {
        let fleet = Fleet::default();
        fleet.refusals.lock().unwrap().insert(
            "10.0.0.3:9117".into(),
            DirectiveError::Transient("connection refused".into()),
        );
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout = step(rollout, &fleet, &draining(1000, drained("w1"))).await;
        assert_eq!(rollout.phase, OsRolloutPhase::Running);
        rollout = step(
            rollout,
            &fleet,
            &draining(1000 + DIRECTIVE_RETRY_WINDOW.as_secs(), drained("w1")),
        )
        .await;
        assert!(matches!(rollout.phase, OsRolloutPhase::Paused { .. }));

        let fleet = Fleet::default();
        fleet.refusals.lock().unwrap().insert(
            "10.0.0.3:9117".into(),
            DirectiveError::Refused("409: not an appliance".into()),
        );
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout = step(rollout, &fleet, &draining(1000, drained("w1"))).await;
        assert!(
            matches!(&rollout.phase, OsRolloutPhase::Paused { reason } if reason.contains("not an appliance"))
        );
    }

    #[tokio::test]
    async fn the_rollout_completes_when_every_node_is_done_or_skipped() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        for node in &mut rollout.nodes {
            if node.phase == OsNodePhase::Pending {
                node.phase = OsNodePhase::Done;
            }
        }
        rollout = step(rollout, &fleet, &context(0)).await;
        assert_eq!(rollout.phase, OsRolloutPhase::Completed);
        assert!(rollout.phase.is_terminal());
    }

    #[test]
    fn update_states_serialise_tagged() {
        let json = serde_json::to_value(OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({"state": "rebooting", "target": "2026.42.0"})
        );
        assert_eq!(
            serde_json::from_value::<OsUpdateState>(serde_json::json!({"state": "idle"})).unwrap(),
            OsUpdateState::Idle
        );
    }

    // -- A state the leader can't take for idle or done (#3492) -----------

    fn unreadable() -> OsUpdateState {
        OsUpdateState::Unreadable {
            file: "/var/lib/reliaburger/os-update.json".into(),
            reason: "schema 2 (this Bun reads schema 1): unknown state \"verifying\"".into(),
        }
    }

    /// What a node's `/v1/version` says about its OS update, read by the
    /// leader: a state that is there and doesn't decode is never idle.
    #[test]
    fn a_state_the_reader_cannot_decode_is_unknown_and_never_idle() {
        let version = |os_update: serde_json::Value| serde_json::json!({"os_version": "2026.41.0", "os_update": os_update});
        for answer in [
            serde_json::json!({"state": "verifying", "target": "2026.42.0"}),
            serde_json::json!({"state": "rebooting", "target": {"version": "2026.42.0"}}),
            serde_json::json!("idle"),
            serde_json::json!({}),
        ] {
            let probe = probe_from_version(&version(answer.clone()), true);
            assert_eq!(probe.update, OsUpdateState::Unknown, "{answer}");
            assert!(probe.update.needs_attention("w1").is_some());
        }
        let read = probe_from_version(&version(serde_json::to_value(unreadable()).unwrap()), true);
        assert_eq!(read.update, unreadable());
        assert_eq!(
            read.update.needs_attention("w1").unwrap(),
            "can't read its saved OS update state (/var/lib/reliaburger/os-update.json: schema \
             2 (this Bun reads schema 1): unknown state \"verifying\"), so it can't tell an \
             update from a fallback; `relish os set-aside --node w1` moves the file aside, then \
             `relish os resume`"
        );
        // A node that isn't an appliance says nothing, and that is idle.
        let plain = probe_from_version(&serde_json::json!({"version": "v0.4.3"}), true);
        assert_eq!(plain.update, OsUpdateState::Idle);
        assert_eq!(OsUpdateState::Idle.needs_attention("w1"), None);
    }

    /// `relish` reads the same field into its own type. A state it can't
    /// decode must not fail the whole answer, and must not be idle.
    #[test]
    fn relish_reads_a_state_it_cannot_decode_as_unknown() {
        let version = |os_update: serde_json::Value| -> crate::relish::client::AgentVersion {
            serde_json::from_value(serde_json::json!({
                "version": "v0.4.3",
                "os_version": "2026.41.0",
                "os_update": os_update,
            }))
            .unwrap()
        };
        assert_eq!(
            version(serde_json::json!({"state": "verifying"})).os_update,
            OsUpdateState::Unknown
        );
        assert_eq!(
            version(serde_json::json!({"state": "failed", "target": 7})).os_update,
            OsUpdateState::Unknown
        );
        assert_eq!(
            version(serde_json::to_value(unreadable()).unwrap()).os_update,
            unreadable()
        );
        let plain: crate::relish::client::AgentVersion =
            serde_json::from_value(serde_json::json!({"version": "v0.4.3"})).unwrap();
        assert_eq!(plain.os_update, OsUpdateState::Idle);
    }

    #[test]
    fn the_unreadable_state_names_its_file_in_the_answer() {
        assert_eq!(
            serde_json::to_value(unreadable()).unwrap(),
            serde_json::json!({
                "state": "unreadable",
                "file": "/var/lib/reliaburger/os-update.json",
                "reason": "schema 2 (this Bun reads schema 1): unknown state \"verifying\"",
            })
        );
    }

    /// A pending node that can't read its saved state pauses the rollout
    /// before anything is drained for it, and a node in a state the leader
    /// doesn't know does too.
    #[tokio::test]
    async fn a_pending_node_in_an_unreadable_or_unknown_state_pauses_before_its_drain() {
        for (update, expected) in [
            (
                unreadable(),
                "w1: can't read its saved OS update state \
                 (/var/lib/reliaburger/os-update.json: schema 2",
            ),
            (
                OsUpdateState::Unknown,
                "w1: reports an OS update state this version doesn't know",
            ),
        ] {
            let fleet = Fleet::default();
            fleet.answers(
                "10.0.0.3:9117",
                Some(OsProbe {
                    os_version: Some("2026.41.0".into()),
                    healthy: true,
                    update,
                    trial: false,
                }),
            );
            let rollout = step(three_nodes(), &fleet, &context(0)).await;
            assert!(
                matches!(&rollout.phase, OsRolloutPhase::Paused { reason } if reason.starts_with(expected)),
                "{:?}",
                rollout.phase
            );
            assert!(!rollout.is_node_cordoned("w1"), "nothing was drained");
            assert!(fleet.directed.lock().unwrap().is_empty());
        }
    }

    /// An updating node that comes back on the target, healthy and off its
    /// trial, is still not done if it can't read its saved state: the
    /// rollout pauses there and the next node isn't touched.
    #[tokio::test]
    async fn an_updating_node_that_cannot_read_its_state_is_not_done() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        fleet.answers(
            "10.0.0.3:9117",
            Some(OsProbe {
                os_version: Some("2026.42.0".into()),
                healthy: true,
                update: unreadable(),
                trial: false,
            }),
        );
        rollout = step(rollout, &fleet, &context(100)).await;
        assert!(
            matches!(&rollout.nodes[0].phase, OsNodePhase::Failed { reason }
                if reason.starts_with("w1: can't read its saved OS update state")),
            "{:?}",
            rollout.nodes[0].phase
        );
        assert!(matches!(rollout.phase, OsRolloutPhase::Paused { .. }));
        // w2 is on the target already; n2 is next, and isn't touched.
        assert_eq!(rollout.nodes[2].phase, OsNodePhase::Pending);
    }

    /// A state the leader doesn't know, on the target: never done, and
    /// not failed until the update's time is up. Then the rollout pauses
    /// and says why. It never moves on to the next node.
    #[tokio::test]
    async fn an_updating_node_in_an_unknown_state_waits_and_then_pauses() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        rollout.nodes[0].since = 100;
        fleet.answers(
            "10.0.0.3:9117",
            Some(OsProbe {
                os_version: Some("2026.42.0".into()),
                healthy: true,
                update: OsUpdateState::Unknown,
                trial: false,
            }),
        );
        rollout = step(rollout, &fleet, &context(200)).await;
        assert_eq!(rollout.nodes[0].phase, OsNodePhase::Updating);
        assert_eq!(rollout.phase, OsRolloutPhase::Running);
        assert_eq!(rollout.nodes[2].phase, OsNodePhase::Pending);

        rollout = step(rollout, &fleet, &context(100 + UPDATE_TIMEOUT.as_secs())).await;
        assert!(
            matches!(&rollout.phase, OsRolloutPhase::Paused { reason }
                if reason.starts_with("w1: still reports an OS update state this version doesn't know after")),
            "{:?}",
            rollout.phase
        );
        assert_eq!(rollout.nodes[2].phase, OsNodePhase::Pending);
    }

    /// The changes `rollout` has recorded, with the node each is about.
    fn changes(rollout: &OsRollout) -> Vec<(OsRolloutChange, Option<&str>, u64)> {
        rollout
            .steps
            .iter()
            .map(|step| (step.change, step.node.as_deref(), step.at))
            .collect()
    }

    /// #3212: every step of a node's update is kept in the rollout's own
    /// record, which lives in Raft, so it outlives the reboots it causes.
    /// The leader that wrote a step can reboot and the step is still there.
    #[tokio::test]
    async fn the_record_keeps_each_step_of_each_nodes_update() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        assert_eq!(changes(&rollout), [(OsRolloutChange::Started, None, 0)]);
        assert_eq!(
            rollout.steps[0].message,
            "OS rollout r1 to 2026.42.0 started: 3 nodes to update, 1 already on it"
        );

        rollout = step(rollout, &fleet, &context(0)).await;
        rollout = step(rollout, &fleet, &draining(20, drained("w1"))).await;
        // Unreachable twice: one reboot, recorded once.
        rollout = step(rollout, &fleet, &context(30)).await;
        rollout = step(rollout, &fleet, &context(35)).await;
        fleet.answers("10.0.0.3:9117", on("2026.42.0"));
        rollout = step(rollout, &fleet, &context(50)).await;
        assert_eq!(
            changes(&rollout),
            [
                (OsRolloutChange::Started, None, 0),
                (OsRolloutChange::Draining, Some("w1"), 0),
                (OsRolloutChange::Updating, Some("w1"), 20),
                (OsRolloutChange::Rebooting, Some("w1"), 30),
                (OsRolloutChange::Back, Some("w1"), 50),
            ]
        );
        let messages: Vec<&str> = rollout.steps.iter().map(|s| s.message.as_str()).collect();
        assert_eq!(
            messages[1..],
            [
                "draining w1 before updating it to 2026.42.0",
                "w1 is drained; told to update to 2026.42.0, it stages the update and reboots",
                "w1 stopped answering after it was told to update: rebooting into 2026.42.0, \
                 most likely",
                "w1 is back on 2026.42.0 and healthy; the rollout uncordons it",
            ]
        );
        assert!(rollout.steps.iter().all(|step| step.rollout_id == "r1"));

        // The next node says so when it reports the reboot itself.
        rollout = step(rollout, &fleet, &context(60)).await;
        rollout = step(rollout, &fleet, &draining(70, drained("n2"))).await;
        fleet.answers(
            "10.0.0.2:9117",
            Some(OsProbe {
                os_version: Some("2026.41.0".into()),
                healthy: true,
                update: OsUpdateState::Rebooting {
                    target: "2026.42.0".into(),
                },
                trial: false,
            }),
        );
        rollout = step(rollout, &fleet, &context(80)).await;
        fleet.answers("10.0.0.2:9117", None);
        rollout = step(rollout, &fleet, &context(85)).await;
        let rebooting: Vec<&OsRolloutStep> = rollout
            .steps
            .iter()
            .filter(|step| step.change == OsRolloutChange::Rebooting)
            .collect();
        assert_eq!(rebooting.len(), 2, "{:?}", rollout.steps);
        assert_eq!(
            rebooting[1].message,
            "n2 staged 2026.42.0 and is rebooting into it"
        );
    }

    /// #3212: a step that changes nothing records nothing, so a waiting
    /// rollout doesn't write to Raft every tick.
    #[tokio::test]
    async fn waiting_records_nothing() {
        let fleet = Fleet::default();
        let rollout = step(three_nodes(), &fleet, &context(0)).await;
        let mut busy = drained("w1");
        busy.moving.push(workload("web", 0));
        let waited = step(rollout.clone(), &fleet, &draining(10, busy)).await;
        assert_eq!(waited, rollout);
    }

    /// #3212: a pause names its node and reason, a resume its new id, and
    /// the steps before the resume stay in the record under the old id.
    #[tokio::test]
    async fn a_pause_and_a_resume_are_steps_too() {
        let fleet = Fleet::default();
        let mut rollout = step(three_nodes(), &fleet, &context(0)).await;
        let mut busy = drained("w1");
        busy.moving.push(workload("web", 2));
        rollout = step(rollout, &fleet, &draining(DRAIN_TIMEOUT.as_secs(), busy)).await;
        let paused = rollout.steps.last().unwrap();
        assert_eq!(paused.change, OsRolloutChange::Paused);
        assert_eq!(paused.node.as_deref(), Some("w1"));
        assert!(
            paused
                .message
                .starts_with("paused: w1: its drain didn't finish in 30 minutes"),
            "{}",
            paused.message
        );

        let resumed = resume(rollout, 5000, Some("w1")).unwrap();
        let last = resumed.steps.last().unwrap();
        assert_eq!(last.change, OsRolloutChange::Resumed);
        assert_eq!(last.rollout_id, "r1-retry");
        assert_eq!(last.at, 5000);
        assert_eq!(
            last.message,
            "resumed as r1-retry; w1 reboots without waiting on its drain (--skip-drain)"
        );
        assert_eq!(resumed.steps[0].rollout_id, "r1");
        let stepped = step(resumed, &fleet, &context(5010)).await;
        let updating = stepped.steps.last().unwrap();
        assert_eq!(updating.change, OsRolloutChange::Updating);
        assert_eq!(
            updating.message,
            "w1: told to update to 2026.42.0 without waiting on its drain (--skip-drain); \
             what's still on it rides the reboot"
        );
    }

    /// #3212: a failed node pauses the rollout with a step naming why.
    #[tokio::test]
    async fn a_node_that_never_comes_back_is_a_paused_step() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        rollout.nodes[0].phase = OsNodePhase::Updating;
        rollout = step(rollout, &fleet, &context(UPDATE_TIMEOUT.as_secs())).await;
        let last = rollout.steps.last().unwrap();
        assert_eq!(last.change, OsRolloutChange::Paused);
        assert_eq!(
            last.message,
            "paused: w1: not back after 45 minutes; relish os resume or relish os abort"
        );
    }

    /// #3212: the end of a rollout, either way, is its last step.
    #[tokio::test]
    async fn completion_and_abort_are_the_last_steps() {
        let fleet = Fleet::default();
        let mut rollout = three_nodes();
        for node in &mut rollout.nodes {
            if node.phase == OsNodePhase::Pending {
                node.phase = OsNodePhase::Done;
            }
        }
        rollout = step(rollout, &fleet, &context(90)).await;
        let last = rollout.steps.last().unwrap();
        assert_eq!(
            (last.change, last.at, last.message.as_str()),
            (
                OsRolloutChange::Completed,
                90,
                "OS rollout r1 complete: every node is on 2026.42.0"
            )
        );

        let mut rollout = three_nodes();
        rollout.abort(120, "aborted by the operator");
        assert!(matches!(rollout.phase, OsRolloutPhase::Aborted { .. }));
        let last = rollout.steps.last().unwrap();
        assert_eq!(
            (last.change, last.at, last.message.as_str()),
            (
                OsRolloutChange::Aborted,
                120,
                "OS rollout r1 aborted: aborted by the operator"
            )
        );
    }

    /// #3212: the record is in Raft, so it keeps only the newest
    /// [`MAX_STEPS`] steps.
    #[test]
    fn the_record_keeps_only_its_newest_steps() {
        let mut rollout = three_nodes();
        for at in 1..=(MAX_STEPS as u64 + 10) {
            rollout.record(at, Some("w1"), OsRolloutChange::Draining, "again".into());
        }
        assert_eq!(rollout.steps.len(), MAX_STEPS);
        assert_eq!(rollout.steps[0].at, 11);
        assert_eq!(rollout.steps.last().unwrap().at, MAX_STEPS as u64 + 10);
    }
}
