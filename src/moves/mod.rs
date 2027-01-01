//! Cold moves: move one replica of an app, and its volumes, to another node
//! (#657).
//!
//! A move is a record in the council that walks through the research's
//! phases (`docs/plans/2026-09-28-research-container-migration.md`, section
//! 5.6), and an ownership epoch per replica that every node checks against
//! a durable fence before it starts anything. Three fences keep two nodes
//! from running one replica:
//!
//! 1. **The council's epoch.** Activation hands the target a new epoch in
//!    the same entry that places the replica there. Every change names the
//!    epoch it was decided at, so a late or duplicated one changes nothing.
//! 2. **The source's fence.** The source writes the move's epoch to its
//!    fence on disk before it stops the replica, and stops it before it
//!    reports. The leader authorises activation only on that report. No
//!    restart and no late assignment can start the replica again there.
//! 3. **The one-way door.** Activation commits before the target can start
//!    anything. After it, nothing puts the source back: a start that fails
//!    is treated as possibly running, and a move that can't tell needs
//!    recovery rather than a rollback.
//!
//! - [`types`]: the record, its phases and the changes that move it.
//! - [`plan`]: the leader's pure decision of a move's next step.
//! - [`node`]: the node's pure decision of what to do about its moves.
//! - [`fence`]: the node's durable fence.

pub mod fence;
pub mod node;
pub mod plan;
pub mod restore;
pub mod serving;
pub mod tombstones;
pub mod types;
pub mod volume;
pub mod writer_lease;

#[cfg(test)]
mod hashing_tests;
#[cfg(test)]
mod lease_model_tests;
#[cfg(test)]
mod model_tests;

pub use types::{
    Admission, Applied, MoveCause, MoveChange, MoveCommand, MoveId, MoveListing, MoveMode,
    MovePhase, MoveRecord, MoveRefusal, Moves, Replica, RestoreArchive, RestoreChoice,
    RestoreCommand, RestoreSource, Transfer, TransferStage, VolumeTransport,
};

/// What the council tells `node` about moves with its placements: the
/// ownership epoch of each replica placed there that a move has touched,
/// and the moves in flight it takes part in.
pub fn node_view(
    state: &crate::council::types::DesiredState,
    node: &crate::meat::NodeId,
) -> (Vec<node::ReplicaGrant>, node::NodeMoves) {
    let grants = state
        .moves
        .epochs
        .iter()
        .filter(|(replica, _)| {
            state
                .scheduling
                .get(&replica.app)
                .is_some_and(|placements| {
                    placements.iter().any(|placement| {
                        placement.ordinal == replica.ordinal && &placement.node_id == node
                    })
                })
        })
        .map(|(replica, epoch)| node::ReplicaGrant {
            replica: replica.clone(),
            epoch: *epoch,
        })
        .collect();
    let mut moves = node::NodeMoves::default();
    for record in state.moves.records.values() {
        let volumes = || record.volumes.clone();
        let order = |peer: &crate::meat::NodeId| node::MoveOrder {
            id: record.id,
            replica: record.replica.clone(),
            epoch: record.epoch,
            phase: record.phase,
            volumes: volumes(),
            peer: Some(peer.clone()),
            sized: record.sized_volumes,
            failover_cut: record.failover.as_ref().map(|facts| facts.cut.clone()),
            restore: record.restore.clone(),
        };
        let live = !record.phase.is_finished();
        // A source also hears of a move that has just ended, so it labels
        // its old copy as a tombstone even when the move finished between
        // two of its polls.
        // ... and of one waiting for an operator's recovery, whose old copy
        // it must keep however old its tombstone is.
        // A move away stops being the source's once a later move (not
        // cancelled: that never took the replica on) brought the replica
        // back to it: labelling its "old" copy then would set the live one
        // aside (#3345). A later move elsewhere doesn't: the source still
        // fences a failover it comes back from, and sets its old copy aside.
        let brought_back = state.moves.records.values().any(|later| {
            later.id > record.id
                && later.replica == record.replica
                && later.phase != MovePhase::Cancelled
                && &later.target == node
        });
        let handed_on = record.carries_volumes
            && !brought_back
            && matches!(
                record.phase,
                MovePhase::Completed | MovePhase::Released | MovePhase::RecoveryRequired
            );
        if &record.source == node && (live || handed_on) {
            moves.outgoing.push(order(&record.target));
        }
        // A target hears of a move that carried volumes for as long as the
        // replica is placed on it after activation, whatever became of the
        // move (released, or needing recovery), so it always switches the
        // copy in before the replica starts; and of a cancelled one, so it
        // clears what it staged.
        let placed_here = state
            .scheduling
            .get(&record.replica.app)
            .is_some_and(|placements| {
                placements.iter().any(|placement| {
                    placement.ordinal == record.replica.ordinal && &placement.node_id == node
                })
            });
        // A stopped app's restore places nothing: its home becomes the
        // target, which switches the restored copy in all the same, before
        // the operator starts the app there (#3265 review).
        let home_here = record.is_restore()
            && state
                .last_placed_nodes
                .get(&record.replica.app)
                .is_some_and(|homes| homes.contains(node));
        // Only for the replica's latest move: one a later move superseded
        // owes nothing, even when the replica is placed here again (it
        // failed over here, away and back), and its staged copy is long
        // gone, so asking for its switch would hold the replica out.
        // The replica's latest move, a cancelled one not counted: a target
        // owes the switch only for that one (#3341).
        let latest = latest_taken(&state.moves, &record.replica) == Some(record.id);
        let switch_owed = record.carries_volumes
            && record.phase.past_activation()
            && latest
            && (placed_here || home_here);
        let staging_to_clear = record.carries_volumes && record.phase == MovePhase::Cancelled;
        if &record.target == node && (live || switch_owed || staging_to_clear) {
            moves.incoming.push(order(&record.source));
        }
    }
    (grants, moves)
}

/// The id of the replica's latest move that wasn't cancelled: the one that
/// last took the replica on (or is taking it on now).
fn latest_taken(moves: &Moves, replica: &Replica) -> Option<MoveId> {
    moves
        .records
        .values()
        .rev()
        .find(|record| &record.replica == replica && record.phase != MovePhase::Cancelled)
        .map(|record| record.id)
}

/// Whether the replica's latest move, not counting cancelled ones, took it
/// off `node`.
pub(crate) fn handed_on_from(moves: &Moves, replica: &Replica, node: &str) -> bool {
    latest_taken(moves, replica)
        .and_then(|id| moves.records.get(&id))
        .is_some_and(|record| record.source.0 == node && record.target.0 != node)
}

/// The nodes whose copy of `app`'s volumes a move holds: the source and
/// target of each move of the app that holds its replica (in flight, or
/// needing recovery). Sorted, without repeats.
pub fn moving_copies(moves: &Moves, app: &crate::meat::types::AppId) -> Vec<String> {
    let mut nodes: Vec<String> = moves
        .held_of(app)
        .filter_map(|replica| moves.latest_for(replica))
        .flat_map(|record| [record.source.0.clone(), record.target.0.clone()])
        .collect();
    nodes.sort();
    nodes.dedup();
    nodes
}

/// Which council a node's move fence belongs to: its root CA, its recovery
/// epoch and recovery id, and the random id it took with its first move. A
/// council recovered with `council recover --force`, or one restored from
/// another cluster's backup, has another, so a fence from before says
/// nothing about its epochs (#657 review, M3). The random id tells apart two
/// clusters with no CA, which would otherwise look alike (#3099).
pub fn council_generation(state: &crate::council::types::DesiredState) -> String {
    use sha2::Digest;
    let root = state
        .security_state
        .certificate_authorities
        .iter()
        .find(|ca| ca.role == crate::sesame::types::CaRole::Root)
        .map(|ca| hex::encode(&sha2::Sha256::digest(&ca.certificate_der)[..8]))
        .unwrap_or_else(|| "no-ca".to_string());
    let recovery = state
        .recovery_id
        .map_or_else(|| "-".to_string(), |id| id.to_string());
    let council = state.moves.council_id.as_deref().unwrap_or("-");
    format!("{root}:{}:{recovery}:{council}", state.recovery_epoch)
}

/// Whether the app has a rollout in flight (#1776), which a move must not
/// race: the target would start a version the source never ran, and the
/// move and the rollout would both spend the app's unavailable budget. The
/// leader's plan also cancels a move whose app gets a new spec before
/// activation, for a rollout that starts after the move.
pub fn rollout_in_flight(
    state: &crate::council::types::DesiredState,
    app: &crate::meat::types::AppId,
) -> bool {
    state
        .rollouts
        .get(app)
        .is_some_and(|rollouts| rollouts.active.is_some())
}

/// What the council knows about a move's app when it admits `change`, read
/// from `state` alone, so every node admits the same way, and the leader
/// can ask before it writes a request the council would refuse (#657).
pub fn admission(
    state: &crate::council::types::DesiredState,
    change: &crate::moves::MoveChange,
) -> crate::moves::Admission {
    let (replica, target) = match change {
        crate::moves::MoveChange::Request {
            replica, target, ..
        } => (replica.clone(), Some(target.clone())),
        crate::moves::MoveChange::Advance { id, .. }
        | crate::moves::MoveChange::Progress { id, .. }
        | crate::moves::MoveChange::Alive { id, .. }
        | crate::moves::MoveChange::Counted { id, .. }
        | crate::moves::MoveChange::WriterLeaseWait { id, .. }
        | crate::moves::MoveChange::Cancel { id, .. }
        | crate::moves::MoveChange::RestoreFailed { id, .. }
        | crate::moves::MoveChange::Resolve { id, .. }
        | crate::moves::MoveChange::RecoveryRequired { id, .. } => {
            match state.moves.records.get(id) {
                Some(record) => (record.replica.clone(), Some(record.target.clone())),
                None => (
                    crate::moves::Replica {
                        app: crate::meat::types::AppId::new("", ""),
                        ordinal: 0,
                    },
                    None,
                ),
            }
        }
    };
    let spec = state.apps.get(&replica.app);
    let source = placed_on(state, &replica);
    let volume_sharers = state
        .scheduling
        .get(&replica.app)
        .is_some_and(|placements| {
            placements.iter().any(|placement| {
                placement.ordinal != replica.ordinal
                    && (Some(&placement.node_id) == source.as_ref()
                        || Some(&placement.node_id) == target.as_ref())
            })
        });
    crate::moves::Admission {
        volume_sharers,
        volumes: spec
            .map(crate::bun::volume_retirement::declared_managed_volumes)
            .unwrap_or_default(),
        sized_volumes: spec.is_some_and(|spec| {
            spec.volumes
                .iter()
                .any(|volume| volume.source.is_none() && volume.size.is_some())
        }),
        placed_on: placed_on(state, &replica),
        spec_fingerprint: spec.map(crate::meat::deploy_types::rollout_fingerprint),
        managed_volumes: spec
            .is_some_and(|spec| spec.volumes.iter().any(|volume| volume.source.is_none())),
        host_paths: spec.is_some_and(crate::cluster::orchestrate::has_host_path_volume),
        daemon_set: spec
            .is_some_and(|spec| matches!(spec.replicas, crate::config::Replicas::DaemonSet)),
        target_retired: target.as_ref().is_some_and(|target| {
            state
                .security_state
                .crl
                .retired_nodes
                .contains_key(&target.0)
        }),
        target_cordoned: target
            .as_ref()
            .is_some_and(|target| state.cordons.is_cordoned(&target.0)),
        rollout_in_flight: crate::moves::rollout_in_flight(state, &replica.app),
        max_unavailable: spec.map_or(1, |spec| {
            crate::meat::deploy_types::DeployConfig::for_app(spec).max_unavailable
        }),
        others_unavailable: others_unavailable(state, &replica.app),
        step_held: state
            .rollouts
            .get(&replica.app)
            .and_then(|rollouts| rollouts.replica_step(replica.ordinal))
            .is_some_and(|step| {
                !matches!(
                    step.holder,
                    crate::meat::deploy_types::StepHolder::Move { .. }
                )
            }),
        stopped: state.stopped_apps.contains(&replica.app),
        replicas: spec.and_then(|spec| match spec.replicas {
            crate::config::Replicas::Fixed(count) => Some(count),
            crate::config::Replicas::DaemonSet => None,
        }),
    }
}

/// The node a replica's ordinal is placed on, if it is.
fn placed_on(
    state: &crate::council::types::DesiredState,
    replica: &crate::moves::Replica,
) -> Option<crate::meat::NodeId> {
    state
        .scheduling
        .get(&replica.app)?
        .iter()
        .find(|placement| placement.ordinal == replica.ordinal)
        .map(|placement| placement.node_id.clone())
}

/// What the app's steps other than its moves' spend of its
/// `max_unavailable`: a rollout's and a drain's. Moves are counted by the
/// moves record itself.
fn others_unavailable(
    state: &crate::council::types::DesiredState,
    app: &crate::meat::types::AppId,
) -> u32 {
    state.rollouts.get(app).map_or(0, |rollouts| {
        let moves: u32 = rollouts
            .relocating
            .iter()
            .filter(|step| {
                matches!(
                    step.holder,
                    crate::meat::deploy_types::StepHolder::Move { .. }
                )
            })
            .map(|step| step.unavailable)
            .sum();
        rollouts.unavailable_in_flight().saturating_sub(moves)
    })
}

#[cfg(test)]
mod view_tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::meat::types::AppId;

    fn with_move(phase: MovePhase) -> crate::council::types::DesiredState {
        let mut state = crate::council::types::DesiredState::default();
        let record = MoveRecord {
            id: MoveId(4),
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            source: NodeId("a".into()),
            target: NodeId("b".into()),
            mode: MoveMode::Cold,
            epoch: 2,
            spec_fingerprint: "v1".into(),
            phase,
            carries_volumes: true,
            volumes: vec!["/data".into()],
            requested_by: "alice".into(),
            cause: crate::moves::MoveCause::Operator,
            requested_at_unix_ms: 1,
            changed_at_unix_ms: 1,
            imported_bytes: 0,
            imported_entries: 0,
            transfer: None,
            sized_volumes: false,
            reason: None,
            stopped_in: None,
            failover: None,
            restore: None,
        };
        state.moves.records.insert(record.id, record);
        state
    }

    /// #657 step 3: a source keeps its tombstone while the move waits for an
    /// operator's recovery, so it must hear of that move, and of one that has
    /// just ended (to label its old copy), but not of one long cancelled.
    #[test]
    fn a_source_hears_of_a_volume_move_that_needs_recovery_or_has_just_ended() {
        let source = NodeId("a".into());
        for (phase, heard) in [
            (MovePhase::RecoveryRequired, true),
            (MovePhase::Completed, true),
            (MovePhase::Released, true),
            (MovePhase::Cancelled, false),
        ] {
            let (_, moves) = node_view(&with_move(phase), &source);
            assert_eq!(!moves.outgoing.is_empty(), heard, "{phase}");
        }
    }

    /// Found by the `failover-recovery` profile (#2114): a replica that
    /// fails over a → b, back b → a, and a → b again is placed on b once
    /// more, which made b hear of the first failover too. Its staged copy
    /// was long gone, so b failed to make it live, left the replica out of
    /// the pass, made the third failover's copy live without the app's
    /// spec (so without its size), and never started the app: "volume
    /// /data already exists with size none". A target owes the switch only
    /// for the replica's latest move: a later one has taken it on since.
    #[test]
    fn a_target_hears_only_the_latest_move_of_a_replica_placed_on_it_again() {
        let mut state = with_move(MovePhase::Completed);
        let first = state.moves.records[&MoveId(4)].clone();
        let back = MoveRecord {
            id: MoveId(5),
            source: first.target.clone(),
            target: first.source.clone(),
            epoch: 3,
            ..first.clone()
        };
        let again = MoveRecord {
            id: MoveId(6),
            epoch: 4,
            phase: MovePhase::ActivationAuthorised,
            ..first.clone()
        };
        for record in [back, again] {
            state.moves.records.insert(record.id, record);
        }
        state.scheduling.insert(
            first.replica.app.clone(),
            vec![crate::meat::Placement {
                node_id: NodeId("b".into()),
                resources: Default::default(),
                ordinal: 0,
            }],
        );
        let (_, moves) = node_view(&state, &NodeId("b".into()));
        let heard: Vec<MoveId> = moves.incoming.iter().map(|order| order.id).collect();
        assert_eq!(heard, vec![MoveId(6)]);
        // Review of #3344: nor does b hear, as a source, of the move that
        // took the replica away (5): it came back since, and labelling the
        // old copy would set the live one aside. a hears only of 6.
        let outgoing = |node: &str| -> Vec<MoveId> {
            node_view(&state, &NodeId(node.into()))
                .1
                .outgoing
                .iter()
                .map(|order| order.id)
                .collect()
        };
        assert_eq!(outgoing("b"), Vec::<MoveId>::new());
        assert_eq!(outgoing("a"), vec![MoveId(6)]);
    }

    /// Re-review of #3344: a move away is superseded for its source only by
    /// a later move that brings the replica back to it. A replica that
    /// moved a → b and then b → c still leaves a its first move: a failover's
    /// old home that returns must fence the replica, and a cold move's
    /// source must set its old copy aside, however far the replica went.
    #[test]
    fn a_source_still_hears_of_its_move_away_after_the_replica_moved_on_elsewhere() {
        let cut = crate::standby::StandbyCut {
            name: "g1-1".into(),
            sequence: 1,
            taken_at_unix_ms: 1,
            recorded_at_unix_ms: 1,
            epoch: 2,
            bytes: 1,
            volume_ids: Default::default(),
        };
        for failover in [false, true] {
            let mut state = with_move(MovePhase::Completed);
            let first = state.moves.records.get_mut(&MoveId(4)).unwrap();
            if failover {
                first.mode = MoveMode::Failover;
                first.failover = Some(crate::moves::types::FailoverFacts {
                    cut: cut.clone(),
                    generation: 1,
                    automatic: true,
                    max_loss_ms: 120_000,
                    cut_age_ms: 1,
                    loss_bound_ms: 1,
                    home_dead_for_ms: None,
                });
            }
            let first = first.clone();
            let onward = MoveRecord {
                id: MoveId(5),
                source: first.target.clone(),
                target: NodeId("c".into()),
                epoch: 3,
                mode: MoveMode::Cold,
                failover: None,
                ..first.clone()
            };
            state.moves.records.insert(onward.id, onward);
            let (_, moves) = node_view(&state, &NodeId("a".into()));
            let heard: Vec<MoveId> = moves.outgoing.iter().map(|order| order.id).collect();
            assert_eq!(heard, vec![MoveId(4)], "failover {failover}");
            if failover {
                assert_eq!(
                    node::fences_due(&moves, &crate::moves::fence::MoveFence::default()),
                    vec![(first.replica.clone(), first.epoch)],
                    "the returning old home fences the replica"
                );
            }
        }
    }

    /// Review of #3344: a later move that was cancelled never took the
    /// replica on, so it doesn't stop the move before it being the latest:
    /// b still owes the switch of the copy that move brought it.
    #[test]
    fn a_cancelled_later_move_leaves_the_move_before_it_the_latest() {
        let mut state = with_move(MovePhase::Completed);
        let first = state.moves.records[&MoveId(4)].clone();
        let cancelled = MoveRecord {
            id: MoveId(5),
            source: first.target.clone(),
            target: NodeId("c".into()),
            epoch: 3,
            phase: MovePhase::Cancelled,
            ..first.clone()
        };
        state.moves.records.insert(cancelled.id, cancelled);
        state.scheduling.insert(
            first.replica.app.clone(),
            vec![crate::meat::Placement {
                node_id: NodeId("b".into()),
                resources: Default::default(),
                ordinal: 0,
            }],
        );
        let (_, moves) = node_view(&state, &NodeId("b".into()));
        let heard: Vec<MoveId> = moves.incoming.iter().map(|order| order.id).collect();
        assert_eq!(heard, vec![MoveId(4)]);
        let (_, source) = node_view(&state, &NodeId("a".into()));
        assert_eq!(
            source
                .outgoing
                .iter()
                .map(|order| order.id)
                .collect::<Vec<_>>(),
            vec![MoveId(4)]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::council::types::DesiredState;

    /// #3099 (R2-2): two clusters with no CA differ once each has taken an
    /// id with its first move, and a recovery changes the generation even
    /// at the same epoch.
    #[test]
    fn credential_free_councils_have_their_own_generation() {
        let mut first = DesiredState::default();
        let mut second = DesiredState::default();
        assert_eq!(council_generation(&first), council_generation(&second));
        first.moves.council_id = Some("aa".into());
        second.moves.council_id = Some("bb".into());
        assert_ne!(council_generation(&first), council_generation(&second));

        let before = council_generation(&first);
        let mut recovered = first.clone();
        recovered.enter_recovery_epoch(0);
        assert_ne!(council_generation(&recovered), before);
        let mut other_recovery = first.clone();
        other_recovery.enter_recovery_epoch(0);
        assert_eq!(recovered.recovery_epoch, other_recovery.recovery_epoch);
        assert_ne!(
            council_generation(&recovered),
            council_generation(&other_recovery),
            "two recoveries at one epoch are two councils"
        );
    }
}
