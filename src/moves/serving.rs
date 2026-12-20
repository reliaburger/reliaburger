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
use super::types::{MoveId, VolumeTransport};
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

/// This node's rule for moving volumes on a cluster without node
/// certificates, from `[security] allow_insecure_volume_transfer`. Bun hands
/// it to the API as an `axum::Extension`; an API without one refuses, as
/// the default config does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VolumeTransferPolicy {
    /// Move volumes between nodes that can't prove who they are
    /// (development only).
    pub allow_insecure: bool,
}

impl VolumeTransferPolicy {
    /// How a target would pull a moved replica's volumes on a cluster whose
    /// node-to-node traffic is `https` (node certificates) or not.
    pub fn transport(policy: Option<&Self>, https: bool) -> VolumeTransport {
        match (https, policy.is_some_and(|policy| policy.allow_insecure)) {
            (true, _) => VolumeTransport::NodeCertificates,
            (false, true) => VolumeTransport::InsecureOptIn,
            (false, false) => VolumeTransport::Unauthenticated,
        }
    }

    /// Whether a source may serve a volume to a peer that showed no node
    /// certificate.
    pub fn serves_unidentified(policy: Option<&Self>, https: bool) -> bool {
        VolumeTransferPolicy::transport(policy, https) == VolumeTransport::InsecureOptIn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_certificates_decide_unless_absent_and_opted_in() {
        let on = VolumeTransferPolicy {
            allow_insecure: true,
        };
        let off = VolumeTransferPolicy::default();
        let cases = [
            (None, true, VolumeTransport::NodeCertificates),
            (Some(&on), true, VolumeTransport::NodeCertificates),
            (None, false, VolumeTransport::Unauthenticated),
            (Some(&off), false, VolumeTransport::Unauthenticated),
            (Some(&on), false, VolumeTransport::InsecureOptIn),
        ];
        for (policy, https, transport) in cases {
            assert_eq!(VolumeTransferPolicy::transport(policy, https), transport);
        }
        assert!(VolumeTransferPolicy::serves_unidentified(Some(&on), false));
        assert!(!VolumeTransferPolicy::serves_unidentified(None, false));
        assert!(
            !VolumeTransferPolicy::serves_unidentified(Some(&on), true),
            "on a TLS cluster a peer always shows its certificate"
        );
    }
}
