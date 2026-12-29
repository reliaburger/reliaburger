//! What a node does about moves (#657): the pure decision, from what the
//! leader assigned it, its fence and what it runs, of what to do next.
//!
//! The leader hands every node its replicas with their ownership epochs, and
//! the moves it takes part in. From those:
//!
//! - A **source** told to stop writes its fence at the move's epoch, then
//!   stops the replica, then reports `Fenced`. The order is the point: once
//!   the fence is on disk, no restart and no late assignment can start the
//!   replica again, so the report can't be wrong.
//! - A **target** holds the incoming replica without starting it, and
//!   reports `Prepared`. It starts the replica only once the council places
//!   it there at an epoch its fence allows, which is activation.
//! - Every node starts an assigned replica only at an epoch its fence allows.

use serde::{Deserialize, Serialize};

use super::fence::MoveFence;
use super::types::{MoveId, MovePhase, Replica};
use crate::meat::NodeId;

/// A replica the council places on a node, at its ownership epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaGrant {
    /// The replica.
    pub replica: Replica,
    /// Its ownership epoch.
    pub epoch: u64,
}

/// A move a node takes part in, as the leader hands it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveOrder {
    /// The move.
    pub id: MoveId,
    /// The replica.
    pub replica: Replica,
    /// The move's epoch: the source fences the replica at it.
    pub epoch: u64,
    /// Where the move stands.
    pub phase: MovePhase,
    /// The mount paths of the managed volumes the move carries; empty for a
    /// replica with none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    /// The other node of the move: the source for a target, the target for
    /// a source. A target fetches the volumes from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<NodeId>,
    /// Whether one of the volumes has a size the target must enforce.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sized: bool,
    /// For a failover (#2114), the standby's cut the target makes its live
    /// volume, in place of a copy pulled from the source. The source, if it
    /// comes back, keeps its own copy aside for an operator, and fences the
    /// replica even after the failover has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_cut: Option<crate::standby::StandbyCut>,
    /// For a restore, the archives the target unpacks instead of pulling
    /// the volumes from its peer (#2115).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<super::types::RestoreSource>,
}

/// The moves one node takes part in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeMoves {
    /// Moves of replicas away from the node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outgoing: Vec<MoveOrder>,
    /// Moves of replicas to the node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incoming: Vec<MoveOrder>,
}

impl NodeMoves {
    /// Whether the node takes part in no move.
    pub fn is_empty(&self) -> bool {
        self.outgoing.is_empty() && self.incoming.is_empty()
    }
}

/// What a node tells the leader about a move. Each one is sent again on
/// every pass while it holds, so a new leader learns it too.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "report")]
pub enum MoveReport {
    /// The target holds the incoming replica and can start it.
    Prepared {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
    },
    /// The source has fenced the replica at `epoch` and it no longer runs.
    Fenced {
        /// The move.
        id: MoveId,
        /// The epoch fenced.
        epoch: u64,
        /// The node reporting.
        node: NodeId,
    },
    /// The target has tried to start the replica at `epoch`. It may be
    /// running even if the start failed.
    Started {
        /// The move.
        id: MoveId,
        /// The epoch it started at.
        epoch: u64,
        /// The node reporting.
        node: NodeId,
    },
    /// The source is hashing the replica's managed volumes for their
    /// manifests, which the target needs before it can copy a byte, and
    /// has read `bytes` in `entries` files, directories and links so far
    /// (#3138). The leader's stall deadline runs from the last growth
    /// here too, so a volume that takes long to hash isn't cancelled
    /// while it's read, and the leader measures the pace from the counts.
    Hashing {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
        /// Bytes of file contents read so far.
        bytes: u64,
        /// Files, directories and links described so far.
        entries: u64,
        /// Whether the manifests are built: nothing more will grow.
        done: bool,
        /// When this hashing started, in milliseconds since the Unix epoch
        /// by the source's clock. A hashing that starts again (one that
        /// failed, or a Bun restart) counts from zero under a later start,
        /// and the leader takes it as a new attempt, not as a count that
        /// went back (#3175).
        started_at_unix_ms: u64,
    },
    /// The target is importing the replica's managed volumes and has
    /// written `bytes` and finished `entries` so far: the leader's stall
    /// deadline runs from the last growth of either, so a large volume
    /// isn't cancelled while it copies, and it measures the import's pace
    /// from the counts, starting at the first byte or entry. Each entry
    /// counts as the hashing's do (#3176): a volume of empty or tiny files
    /// moves few bytes, and syncs every file. Zero of both means the target
    /// is still waiting for the source's manifests.
    Importing {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
        /// Bytes written so far.
        bytes: u64,
        /// Files, directories and links made (and synced) so far.
        entries: u64,
        /// When this import started, in milliseconds since the Unix epoch
        /// by the target's clock. An import that fails and starts again
        /// counts from zero under a later start (#3175).
        started_at_unix_ms: u64,
    },
    /// The target holds a durable, verified copy of the replica's managed
    /// volumes for the move at `epoch` (its import receipt is on disk).
    Imported {
        /// The move.
        id: MoveId,
        /// The move's epoch.
        epoch: u64,
        /// The node reporting.
        node: NodeId,
    },
    /// The node can't take part in the move, and says why before the
    /// source stops the replica (#657 step 2 review round 2): the leader
    /// cancels the move.
    Refused {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
        /// Why.
        reason: String,
    },
    /// The replica runs healthy on the target.
    Healthy {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
    },
    /// The target of a restore holds the restored copy at the live path
    /// (#3265 review): for a stopped app, nothing starts there to say so.
    Switched {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
    },
    /// The target of a restore couldn't unpack its archive, and never will
    /// (#2115): the archive is missing, corrupted, truncated, sealed under
    /// another key or by another cluster, or this node has no key to open
    /// it. `code` is the archive reader's stable name for it.
    RestoreFailed {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
        /// The archive reader's code.
        code: String,
        /// Why, in words.
        reason: String,
    },
}

/// What a node posts to the leader's `POST /v1/moves/report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeReports {
    /// The node reporting. Every report must name it.
    pub node: String,
    /// What it reports.
    pub reports: Vec<MoveReport>,
}

impl MoveReport {
    /// The move it's about.
    pub fn id(&self) -> MoveId {
        match self {
            MoveReport::Prepared { id, .. }
            | MoveReport::Fenced { id, .. }
            | MoveReport::Started { id, .. }
            | MoveReport::Imported { id, .. }
            | MoveReport::Importing { id, .. }
            | MoveReport::Hashing { id, .. }
            | MoveReport::Refused { id, .. }
            | MoveReport::RestoreFailed { id, .. }
            | MoveReport::Switched { id, .. }
            | MoveReport::Healthy { id, .. } => *id,
        }
    }

    /// The node that sent it.
    pub fn node(&self) -> &NodeId {
        match self {
            MoveReport::Prepared { node, .. }
            | MoveReport::Fenced { node, .. }
            | MoveReport::Started { node, .. }
            | MoveReport::Imported { node, .. }
            | MoveReport::Importing { node, .. }
            | MoveReport::Hashing { node, .. }
            | MoveReport::Refused { node, .. }
            | MoveReport::RestoreFailed { node, .. }
            | MoveReport::Switched { node, .. }
            | MoveReport::Healthy { node, .. } => node,
        }
    }
}

/// One thing a node does. A node carries them out in order and stops at the
/// first that fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeAction {
    /// Fence the replica at `epoch`, durably.
    Fence {
        /// The replica.
        replica: Replica,
        /// The epoch.
        epoch: u64,
    },
    /// Stop the replica.
    Stop(Replica),
    /// Carry on running the replica, now at `epoch`: the council handed
    /// this node a new epoch for an execution it never stopped.
    Adopt {
        /// The replica.
        replica: Replica,
        /// The new epoch.
        epoch: u64,
    },
    /// Start the replica at `epoch`.
    Start {
        /// The replica.
        replica: Replica,
        /// The epoch.
        epoch: u64,
    },
    /// Tell the leader.
    Report(MoveReport),
}

/// What a node runs, as the model in `model_tests` sees it: each replica,
/// the epoch it was started at, and the runtime's word for its state
/// (`starting`, `ready`, `stopping`, `failed`). A real node's runtime
/// doesn't know the epoch; nothing but the model reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// The replica.
    pub replica: Replica,
    /// The epoch it was started at.
    pub epoch: u64,
    /// The runtime's word for its state.
    pub state: &'static str,
}

/// A replica the node has an instance of, as its runtime reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    /// The replica.
    pub replica: Replica,
    /// Whether it passes its health checks.
    pub healthy: bool,
}

/// Whether an instance the runtime reports in `state` may still run, for a
/// source deciding whether it may report `Fenced` (#657 review, H1). Only an
/// instance the runtime says has stopped is out; a failed one counts unless
/// its exit is confirmed, and so does any state this code doesn't know.
pub fn may_still_run(state: &str, exit_confirmed: bool, runtime_unknown: bool) -> bool {
    if runtime_unknown {
        return true;
    }
    match state {
        "stopped" => false,
        "failed" => !exit_confirmed,
        _ => true,
    }
}

/// The fences the node must write before anything else: each replica a
/// move tells it to give up, at the move's epoch, where its fence is lower,
/// and each a failover took from it, however that failover ended.
pub fn fences_due(moves: &NodeMoves, fence: &MoveFence) -> Vec<(Replica, u64)> {
    let mut fence = fence.clone();
    moves
        .outgoing
        .iter()
        // A failover's old home hears of it only once it's back, often after
        // the failover has ended: it fences all the same (#2114).
        .filter(|order| {
            order.phase.source_told_to_stop()
                && (!order.phase.is_finished() || order.failover_cut.is_some())
        })
        .filter(|order| fence.retire(&order.replica, order.epoch))
        .map(|order| (order.replica.clone(), order.epoch))
        .collect()
}

/// The epoch the council grants `replica` here at: from `grants`, or 0
/// for a replica no move has touched.
pub fn granted_epoch(grants: &[ReplicaGrant], replica: &Replica) -> u64 {
    grants
        .iter()
        .find(|grant| &grant.replica == replica)
        .map_or(0, |grant| grant.epoch)
}

/// Whether the node may run `replica`, placed here at its granted epoch.
/// A replica it isn't allowed stops, and its ordinal is left out of what
/// the node deploys.
pub fn may_run(grants: &[ReplicaGrant], fence: &MoveFence, replica: &Replica) -> bool {
    fence.allows(replica, granted_epoch(grants, replica))
}

/// What the node tells the leader, given what it runs once it has acted.
/// `placed` says whether the council places the replica on this node.
// Each input is a separate fact the node reads from a separate place; a
// struct to carry them would only rename the arguments.
#[allow(clippy::too_many_arguments)]
pub fn reports(
    node: &NodeId,
    grants: &[ReplicaGrant],
    moves: &NodeMoves,
    fence: &MoveFence,
    observed: &[Observed],
    placed: impl Fn(&Replica) -> bool,
    ready_for: impl Fn(&Replica) -> bool,
    imported: impl Fn(MoveId) -> bool,
) -> Vec<MoveReport> {
    let mut reports = Vec::new();
    let seen = |replica: &Replica| observed.iter().find(|run| &run.replica == replica);
    for order in &moves.outgoing {
        if order.phase.source_told_to_stop()
            && !order.phase.is_finished()
            && fence.retired_at(&order.replica) >= Some(order.epoch)
            && seen(&order.replica).is_none()
        {
            reports.push(MoveReport::Fenced {
                id: order.id,
                epoch: order.epoch,
                node: node.clone(),
            });
        }
    }
    for order in &moves.incoming {
        let target_epoch = order.epoch + 1;
        // The node runs the replica at the move's own epoch: activation
        // placed it here at that epoch, and the fence lets it run.
        let runs_it = || {
            placed(&order.replica)
                && granted_epoch(grants, &order.replica) >= target_epoch
                && may_run(grants, fence, &order.replica)
                && seen(&order.replica).is_some()
        };
        let report = match order.phase {
            MovePhase::Requested if ready_for(&order.replica) => MoveReport::Prepared {
                id: order.id,
                node: node.clone(),
            },
            MovePhase::SourceFenced if imported(order.id) => MoveReport::Imported {
                id: order.id,
                epoch: order.epoch,
                node: node.clone(),
            },
            MovePhase::ActivationAuthorised | MovePhase::Active if runs_it() => {
                MoveReport::Started {
                    id: order.id,
                    epoch: target_epoch,
                    node: node.clone(),
                }
            }
            MovePhase::SourceIndependent
                if runs_it() && seen(&order.replica).is_some_and(|run| run.healthy) =>
            {
                MoveReport::Healthy {
                    id: order.id,
                    node: node.clone(),
                }
            }
            _ => continue,
        };
        reports.push(report);
    }
    reports
}

/// Decide what `node` does next about moves: the composition a real node
/// carries out across its reconciler pass, as one list of actions, which the
/// model in `model_tests` runs.
///
/// `grants` are the replicas the council places on the node, `moves` the
/// moves it takes part in, `fence` its fence and `running` its runtime's
/// inventory now. `ready_for` says whether the node has what it needs to
/// start an incoming replica (its image pulled).
///
/// Reports read the inventory as it is now, before this pass's stops and
/// starts take effect, as a real node's do: a stop takes time, so a source
/// reports `Fenced` only on a later pass, once nothing of the replica is
/// left (#657 review, H1), and a target reports `Started` once its runtime
/// lists the instance.
pub fn decide(
    node: &NodeId,
    grants: &[ReplicaGrant],
    moves: &NodeMoves,
    fence: &MoveFence,
    running: &[Running],
    ready_for: impl Fn(&Replica) -> bool,
) -> Vec<NodeAction> {
    let mut actions = Vec::new();
    let mut fence = fence.clone();
    let observed: Vec<Observed> = running
        .iter()
        .filter(|run| may_still_run(run.state, false, false))
        .map(|run| Observed {
            replica: run.replica.clone(),
            healthy: run.state == "ready",
        })
        .collect();

    // 1. Fence what the node gives up, durably, before anything else.
    for (replica, epoch) in fences_due(moves, &fence) {
        fence.retire(&replica, epoch);
        actions.push(NodeAction::Fence { replica, epoch });
    }

    // 2. Stop what the node may no longer run. A replica runs here only
    //    if the council places it here at an epoch the fence allows; one
    //    the node gave up and that isn't placed here stops too.
    let placed = |replica: &Replica| grants.iter().any(|grant| &grant.replica == replica);
    for run in running {
        let allowed = if placed(&run.replica) {
            may_run(grants, &fence, &run.replica)
        } else {
            fence.retired_at(&run.replica).is_none()
        };
        if !allowed {
            if run.state != "stopping" {
                actions.push(NodeAction::Stop(run.replica.clone()));
            }
            continue;
        }
        // The same execution, still this node's, now at the epoch granted.
        let epoch = granted_epoch(grants, &run.replica);
        if placed(&run.replica) && epoch > run.epoch {
            actions.push(NodeAction::Adopt {
                replica: run.replica.clone(),
                epoch,
            });
        }
    }

    // 3. Start what the council places here at an epoch the fence allows.
    for grant in grants {
        let runs = running.iter().any(|run| run.replica == grant.replica);
        if !runs && fence.allows(&grant.replica, grant.epoch) {
            actions.push(NodeAction::Start {
                replica: grant.replica.clone(),
                epoch: grant.epoch,
            });
        }
    }

    // 4. Report, from the inventory as it stands.
    // The model's replica carries no volume, so there's nothing to import.
    for report in reports(
        node,
        grants,
        moves,
        &fence,
        &observed,
        placed,
        ready_for,
        |_| true,
    ) {
        actions.push(NodeAction::Report(report));
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;

    fn web() -> Replica {
        Replica {
            app: AppId::new("web", "default"),
            ordinal: 0,
        }
    }

    fn node(name: &str) -> NodeId {
        NodeId(name.into())
    }

    fn order(phase: MovePhase) -> MoveOrder {
        MoveOrder {
            id: MoveId(1),
            replica: web(),
            epoch: 0,
            phase,
            volumes: Vec::new(),
            peer: None,
            sized: false,
            failover_cut: None,
            restore: None,
        }
    }

    fn run(epoch: u64) -> Running {
        Running {
            replica: web(),
            epoch,
            state: "ready",
        }
    }

    fn grant(epoch: u64) -> ReplicaGrant {
        ReplicaGrant {
            replica: web(),
            epoch,
        }
    }

    #[test]
    fn a_source_fences_before_it_stops_and_reports_last() {
        let moves = NodeMoves {
            outgoing: vec![order(MovePhase::Prepared)],
            incoming: vec![],
        };
        let actions = decide(
            &node("a"),
            &[grant(0)],
            &moves,
            &MoveFence::default(),
            &[run(0)],
            |_| true,
        );
        assert_eq!(
            actions,
            vec![
                NodeAction::Fence {
                    replica: web(),
                    epoch: 0
                },
                NodeAction::Stop(web()),
            ]
        );
        // The stop takes time: while the runtime lists the replica as
        // stopping, there's no report.
        let mut fence = MoveFence::default();
        fence.retire(&web(), 0);
        let stopping = Running {
            state: "stopping",
            ..run(0)
        };
        let actions = decide(&node("a"), &[grant(0)], &moves, &fence, &[stopping], |_| {
            true
        });
        assert!(actions.is_empty(), "{actions:?}");
        let actions = decide(&node("a"), &[grant(0)], &moves, &fence, &[], |_| true);
        assert_eq!(
            actions,
            vec![NodeAction::Report(MoveReport::Fenced {
                id: MoveId(1),
                epoch: 0,
                node: node("a")
            })]
        );
    }

    #[test]
    fn a_source_asked_only_to_get_ready_keeps_running() {
        let moves = NodeMoves {
            outgoing: vec![order(MovePhase::Requested)],
            incoming: vec![],
        };
        let actions = decide(
            &node("a"),
            &[grant(0)],
            &moves,
            &MoveFence::default(),
            &[run(0)],
            |_| true,
        );
        assert!(actions.is_empty(), "{actions:?}");
    }

    #[test]
    fn a_late_assignment_cannot_restart_a_fenced_replica() {
        let mut fence = MoveFence::default();
        fence.retire(&web(), 0);
        // The assignment from before the move, arriving after the fence.
        let actions = decide(
            &node("a"),
            &[grant(0)],
            &NodeMoves::default(),
            &fence,
            &[],
            |_| true,
        );
        assert!(actions.is_empty(), "{actions:?}");
    }

    #[test]
    fn a_cancelled_move_hands_the_source_a_new_epoch_it_may_run() {
        let mut fence = MoveFence::default();
        fence.retire(&web(), 0);
        let actions = decide(
            &node("a"),
            &[grant(1)],
            &NodeMoves::default(),
            &fence,
            &[],
            |_| true,
        );
        assert_eq!(
            actions,
            vec![NodeAction::Start {
                replica: web(),
                epoch: 1
            }]
        );
    }

    #[test]
    fn a_target_holds_the_incoming_replica_without_starting_it() {
        let moves = NodeMoves {
            outgoing: vec![],
            incoming: vec![order(MovePhase::Requested)],
        };
        let actions = decide(&node("b"), &[], &moves, &MoveFence::default(), &[], |_| {
            true
        });
        assert_eq!(
            actions,
            vec![NodeAction::Report(MoveReport::Prepared {
                id: MoveId(1),
                node: node("b")
            })]
        );
        let not_ready = decide(&node("b"), &[], &moves, &MoveFence::default(), &[], |_| {
            false
        });
        assert!(not_ready.is_empty(), "no image yet, no report");
    }

    #[test]
    fn a_target_starts_once_activation_places_the_replica_there() {
        let moves = NodeMoves {
            outgoing: vec![],
            incoming: vec![order(MovePhase::ActivationAuthorised)],
        };
        let actions = decide(
            &node("b"),
            &[grant(1)],
            &moves,
            &MoveFence::default(),
            &[],
            |_| true,
        );
        assert_eq!(
            actions,
            vec![NodeAction::Start {
                replica: web(),
                epoch: 1
            }]
        );
        // Once its runtime lists the instance, whatever the start answered.
        let starting = Running {
            epoch: 1,
            state: "starting",
            ..run(1)
        };
        let actions = decide(
            &node("b"),
            &[grant(1)],
            &moves,
            &MoveFence::default(),
            &[starting],
            |_| true,
        );
        assert_eq!(
            actions,
            vec![NodeAction::Report(MoveReport::Started {
                id: MoveId(1),
                epoch: 1,
                node: node("b")
            })]
        );
    }

    #[test]
    fn a_node_that_gave_a_replica_up_and_restarted_stops_it_if_it_still_runs() {
        // Bun crashed between writing the fence and stopping the replica;
        // the container kept running.
        let mut fence = MoveFence::default();
        fence.retire(&web(), 0);
        let actions = decide(
            &node("a"),
            &[],
            &NodeMoves::default(),
            &fence,
            &[run(0)],
            |_| true,
        );
        assert_eq!(actions, vec![NodeAction::Stop(web())]);
    }

    #[test]
    fn only_moves_that_told_the_source_to_stop_are_fenced_once() {
        let mut moves = NodeMoves {
            outgoing: vec![order(MovePhase::Requested)],
            incoming: vec![],
        };
        assert!(fences_due(&moves, &MoveFence::default()).is_empty());
        moves.outgoing[0].phase = MovePhase::Prepared;
        assert_eq!(fences_due(&moves, &MoveFence::default()), vec![(web(), 0)]);
        let mut fence = MoveFence::default();
        fence.retire(&web(), 0);
        assert!(fences_due(&moves, &fence).is_empty(), "already on disk");
        moves.outgoing[0].phase = MovePhase::Cancelled;
        assert!(fences_due(&moves, &MoveFence::default()).is_empty());
    }

    #[test]
    fn a_source_reports_fenced_only_once_nothing_of_the_replica_runs() {
        let moves = NodeMoves {
            outgoing: vec![order(MovePhase::Prepared)],
            incoming: vec![],
        };
        let mut fence = MoveFence::default();
        fence.retire(&web(), 0);
        let still_running = [Observed {
            replica: web(),
            healthy: true,
        }];
        let reported = reports(
            &node("a"),
            &[],
            &moves,
            &fence,
            &still_running,
            |_| false,
            |_| true,
            |_| true,
        );
        assert!(reported.is_empty(), "{reported:?}");
        let reported = reports(
            &node("a"),
            &[],
            &moves,
            &fence,
            &[],
            |_| false,
            |_| true,
            |_| true,
        );
        assert_eq!(
            reported,
            vec![MoveReport::Fenced {
                id: MoveId(1),
                epoch: 0,
                node: node("a")
            }]
        );
    }

    #[test]
    fn a_target_reports_started_only_at_the_moves_own_epoch() {
        let moves = NodeMoves {
            outgoing: vec![],
            incoming: vec![order(MovePhase::ActivationAuthorised)],
        };
        let runs = [Observed {
            replica: web(),
            healthy: false,
        }];
        // Placed here, but at the old epoch: an assignment from before
        // activation. Not the move's start.
        let stale = reports(
            &node("b"),
            &[],
            &moves,
            &MoveFence::default(),
            &runs,
            |_| true,
            |_| true,
            |_| true,
        );
        assert!(stale.is_empty(), "{stale:?}");
        let started = reports(
            &node("b"),
            &[grant(1)],
            &moves,
            &MoveFence::default(),
            &runs,
            |_| true,
            |_| true,
            |_| true,
        );
        assert_eq!(
            started,
            vec![MoveReport::Started {
                id: MoveId(1),
                epoch: 1,
                node: node("b")
            }]
        );
    }

    #[test]
    fn a_target_reports_healthy_once_the_replica_passes_its_checks() {
        let moves = NodeMoves {
            outgoing: vec![],
            incoming: vec![order(MovePhase::SourceIndependent)],
        };
        let unhealthy = [Observed {
            replica: web(),
            healthy: false,
        }];
        assert!(
            reports(
                &node("b"),
                &[grant(1)],
                &moves,
                &MoveFence::default(),
                &unhealthy,
                |_| true,
                |_| true,
                |_| true
            )
            .is_empty()
        );
        let healthy = [Observed {
            replica: web(),
            healthy: true,
        }];
        assert_eq!(
            reports(
                &node("b"),
                &[grant(1)],
                &moves,
                &MoveFence::default(),
                &healthy,
                |_| true,
                |_| true,
                |_| true
            ),
            vec![MoveReport::Healthy {
                id: MoveId(1),
                node: node("b")
            }]
        );
    }

    #[test]
    fn a_replica_moved_back_runs_again_only_above_its_old_fence() {
        // a -> b at epoch 0 (a fenced 0), then b -> a: a holds epoch 2.
        let mut fence = MoveFence::default();
        fence.retire(&web(), 0);
        assert!(!may_run(&[], &fence, &web()), "never moved back: epoch 0");
        assert!(may_run(&[grant(2)], &fence, &web()));
    }

    #[test]
    fn a_target_reports_imported_only_once_its_copy_is_durable() {
        let moves = NodeMoves {
            outgoing: vec![],
            incoming: vec![order(MovePhase::SourceFenced)],
        };
        let none = reports(
            &node("b"),
            &[],
            &moves,
            &MoveFence::default(),
            &[],
            |_| false,
            |_| true,
            |_| false,
        );
        assert!(none.is_empty());
        let done = reports(
            &node("b"),
            &[],
            &moves,
            &MoveFence::default(),
            &[],
            |_| false,
            |_| true,
            |id| id == MoveId(1),
        );
        assert_eq!(
            done,
            vec![MoveReport::Imported {
                id: MoveId(1),
                epoch: 0,
                node: node("b")
            }]
        );
    }
}
