//! What a source serves its frozen volumes from (#657 step 2).
//!
//! A source decides whether to serve a move's volumes from the move as the
//! leader last handed it out in its placement poll, not from its own copy of
//! the council's state: a node outside the council, or a learner lagging
//! behind, may not hold the record at all. The placement reconciler records
//! each pass's outgoing moves here, and the API reads them. The manifests a
//! source builds (hashing every byte of the volume) are kept with the move,
//! so a target that asks again doesn't make it hash the volume again.
//!
//! Keyed by node name as well as move, because a test process runs several
//! nodes side by side.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

use super::node::MoveOrder;
use super::types::MoveId;
use super::volume::VolumeManifest;

#[derive(Default)]
struct Served {
    order: Option<MoveOrder>,
    manifests: Option<Arc<Vec<VolumeManifest>>>,
}

static SERVED: LazyLock<Mutex<BTreeMap<(String, MoveId), Served>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// A `std::sync::Mutex` held only for map lookups and inserts, never across
// an `.await`: both callers are short synchronous critical sections.
fn served() -> std::sync::MutexGuard<'static, BTreeMap<(String, MoveId), Served>> {
    SERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record the moves `node` is the source of, as its latest poll gave them.
/// Moves no longer listed are forgotten, with their manifests.
pub fn record_outgoing(node: &str, outgoing: &[MoveOrder]) {
    let mut served = served();
    served.retain(|(owner, id), _| owner != node || outgoing.iter().any(|order| order.id == *id));
    for order in outgoing {
        served
            .entry((node.to_string(), order.id))
            .or_default()
            .order = Some(order.clone());
    }
}

/// The move `node` is the source of, as the leader last handed it out.
pub fn outgoing(node: &str, id: MoveId) -> Option<MoveOrder> {
    served()
        .get(&(node.to_string(), id))
        .and_then(|served| served.order.clone())
}

/// The manifests already built for the move, if any.
pub fn manifests(node: &str, id: MoveId) -> Option<Arc<Vec<VolumeManifest>>> {
    served()
        .get(&(node.to_string(), id))
        .and_then(|served| served.manifests.clone())
}

/// Keep the manifests built for the move, while the move is listed.
pub fn keep_manifests(node: &str, id: MoveId, manifests: Arc<Vec<VolumeManifest>>) {
    if let Some(served) = served().get_mut(&(node.to_string(), id)) {
        served.manifests = Some(manifests);
    }
}
