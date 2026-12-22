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
pub mod types;

#[cfg(test)]
mod model_tests;

pub use types::{
    Admission, Applied, MoveChange, MoveCommand, MoveId, MoveListing, MoveMode, MovePhase,
    MoveRecord, MoveRefusal, Moves, Replica,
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
    for record in state.moves.live() {
        let order = || node::MoveOrder {
            id: record.id,
            replica: record.replica.clone(),
            epoch: record.epoch,
            phase: record.phase,
        };
        if &record.source == node {
            moves.outgoing.push(order());
        }
        if &record.target == node {
            moves.incoming.push(order());
        }
    }
    (grants, moves)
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
