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
    /// The replica runs healthy on the target.
    Healthy {
        /// The move.
        id: MoveId,
        /// The node reporting.
        node: NodeId,
    },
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

/// What a node runs: each replica, the epoch it was started at, and
/// whether it's healthy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// The replica.
    pub replica: Replica,
    /// The epoch it was started at.
    pub epoch: u64,
    /// Whether it passes its health checks.
    pub healthy: bool,
}

/// Decide what `node` does next about moves.
///
/// `grants` are the replicas the council places on the node, `moves` the
/// moves it takes part in, `fence` its fence and `running` what it runs.
/// `ready_for` says whether the node has what it needs to start an
/// incoming replica (its image pulled).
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
    let is_running = |replica: &Replica| running.iter().any(|run| &run.replica == replica);

    // A source told to stop: fence, stop, then report.
    for order in &moves.outgoing {
        if !order.phase.source_told_to_stop() || order.phase.is_finished() {
            continue;
        }
        if fence.retire(&order.replica, order.epoch) {
            actions.push(NodeAction::Fence {
                replica: order.replica.clone(),
                epoch: order.epoch,
            });
        }
    }

    // Nothing runs at an epoch its fence covers, whoever placed it. A
    // replica that runs at an older epoch than the one granted here is the
    // same execution, still this node's: it takes the new epoch.
    for run in running {
        if !fence.allows(&run.replica, run.epoch) {
            actions.push(NodeAction::Stop(run.replica.clone()));
            continue;
        }
        let granted = grants.iter().find(|grant| grant.replica == run.replica);
        if let Some(grant) = granted
            .filter(|grant| grant.epoch > run.epoch && fence.allows(&grant.replica, grant.epoch))
        {
            actions.push(NodeAction::Adopt {
                replica: grant.replica.clone(),
                epoch: grant.epoch,
            });
        }
    }

    for order in &moves.outgoing {
        if order.phase.source_told_to_stop()
            && !order.phase.is_finished()
            && fence.retired_at(&order.replica) >= Some(order.epoch)
        {
            actions.push(NodeAction::Report(MoveReport::Fenced {
                id: order.id,
                epoch: order.epoch,
                node: node.clone(),
            }));
        }
    }

    // Start what the council grants here at an epoch the fence allows.
    for grant in grants {
        if fence.allows(&grant.replica, grant.epoch) && !is_running(&grant.replica) {
            actions.push(NodeAction::Start {
                replica: grant.replica.clone(),
                epoch: grant.epoch,
            });
        }
    }

    for order in &moves.incoming {
        let report = match order.phase {
            MovePhase::Requested if ready_for(&order.replica) => MoveReport::Prepared {
                id: order.id,
                node: node.clone(),
            },
            MovePhase::ActivationAuthorised | MovePhase::Active => {
                let target_epoch = order.epoch + 1;
                let started = running
                    .iter()
                    .any(|run| run.replica == order.replica && run.epoch >= target_epoch)
                    || actions.iter().any(|action| {
                        matches!(action, NodeAction::Start { replica, epoch }
                            if *replica == order.replica && *epoch >= target_epoch)
                    });
                if !started {
                    continue;
                }
                MoveReport::Started {
                    id: order.id,
                    epoch: target_epoch,
                    node: node.clone(),
                }
            }
            MovePhase::SourceIndependent => {
                let healthy = running.iter().any(|run| {
                    run.replica == order.replica && run.epoch > order.epoch && run.healthy
                });
                if !healthy {
                    continue;
                }
                MoveReport::Healthy {
                    id: order.id,
                    node: node.clone(),
                }
            }
            _ => continue,
        };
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
        }
    }

    fn run(epoch: u64) -> Running {
        Running {
            replica: web(),
            epoch,
            healthy: true,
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
                NodeAction::Report(MoveReport::Fenced {
                    id: MoveId(1),
                    epoch: 0,
                    node: node("a")
                }),
            ]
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
            vec![
                NodeAction::Start {
                    replica: web(),
                    epoch: 1
                },
                NodeAction::Report(MoveReport::Started {
                    id: MoveId(1),
                    epoch: 1,
                    node: node("b")
                }),
            ]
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
}
