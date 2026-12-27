//! What the leader tells each node about the standbys it takes part in
//! (#2114), and the copy of it each node keeps for its API.
//!
//! Every placement poll carries the node's [`StandbyOrder`]s: the apps it's
//! the home of, which it takes cuts of and serves to their standby, and the
//! apps it's the standby of, which it pulls cuts for. A home decides whether
//! to serve a cut from the order the leader last handed it, not from its own
//! copy of the council's state, which a node outside the council doesn't
//! hold (the same rule as a move's source, #657 step 2 review, S2-5).

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

use super::types::{StandbyCut, StandbyPhase};
use crate::meat::NodeId;
use crate::meat::types::AppId;

/// One standby a node takes part in, as the leader hands it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyOrder {
    /// The app.
    pub app: AppId,
    /// The node the cuts are taken on.
    pub home: NodeId,
    /// The node that receives them.
    pub node: NodeId,
    /// The assignment's generation: a cut is taken and reported for it.
    pub generation: u64,
    /// How often a cut is due: half the app's `max_loss`, in milliseconds.
    pub interval_ms: u64,
    /// The replica's ownership epoch now (#657): the home names it in each
    /// cut it takes.
    pub epoch: u64,
    /// The mount paths of the app's managed volumes.
    pub volumes: Vec<String>,
    /// The newest cut the leader has recorded for this generation: the next
    /// incremental send's parent, which neither side may prune.
    pub last_cut: Option<StandbyCut>,
    /// A cut of an earlier generation both nodes hold, which the first send
    /// of this one may go against instead of a full seed: after a failover,
    /// the cut it activated, which the old home (now the standby) took
    /// itself and the new home received ([`crate::standby::failover`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<StandbyCut>,
}

impl StandbyOrder {
    /// Whether a new cut is due, given how long ago this standby last
    /// received one whole (`None`: not since its Bun started). It's
    /// measured on the standby's own monotonic clock, never against the
    /// time the home's clock put on the cut (review of #3268): a cut is
    /// due when none is recorded, when this node hasn't received one since
    /// it started, or an interval after the last it received.
    pub fn due(&self, since_last_received: Option<std::time::Duration>) -> bool {
        self.last_cut.is_none()
            || since_last_received
                .is_none_or(|since| since.as_millis() >= u128::from(self.interval_ms))
    }
}

/// The standbys `node` takes part in, as home or standby, from desired
/// state. A lost standby has no node, so it takes none.
pub fn node_view(state: &crate::council::types::DesiredState, node: &NodeId) -> Vec<StandbyOrder> {
    state
        .standbys
        .records
        .values()
        .filter(|record| record.phase != StandbyPhase::Lost)
        .filter_map(|record| {
            let standby = record.node.clone()?;
            if &record.home != node && &standby != node {
                return None;
            }
            let spec = state.apps.get(&record.app)?;
            let standby_spec = spec.standby.as_ref()?;
            let ordinal = state
                .scheduling
                .get(&record.app)
                .and_then(|placements| placements.first())
                .map_or(0, |placement| placement.ordinal);
            let epoch = state.moves.epoch(&crate::moves::Replica {
                app: record.app.clone(),
                ordinal,
            });
            Some(StandbyOrder {
                app: record.app.clone(),
                home: record.home.clone(),
                node: standby,
                generation: record.generation,
                interval_ms: u64::try_from(standby_spec.copy_interval().as_millis())
                    .unwrap_or(u64::MAX),
                epoch,
                volumes: spec
                    .volumes
                    .iter()
                    .filter(|volume| volume.source.is_none())
                    .map(|volume| volume.path.display().to_string())
                    .collect(),
                last_cut: record.last_cut.clone(),
                base: record.base.clone(),
            })
        })
        .collect()
}

static ORDERS: LazyLock<Mutex<BTreeMap<String, Vec<StandbyOrder>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// A `std::sync::Mutex` held only to swap or copy a short list, never
// across an `.await`: every caller is a short synchronous critical section.
fn orders() -> std::sync::MutexGuard<'static, BTreeMap<String, Vec<StandbyOrder>>> {
    ORDERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record the orders `node`'s last placement poll handed it. Keyed by node
/// name, because a test process runs several nodes side by side.
pub fn record(node: &str, current: &[StandbyOrder]) {
    orders().insert(node.to_string(), current.to_vec());
}

/// The order `node` was last handed for `app`, if it takes part in it.
pub fn order(node: &str, app: &AppId) -> Option<StandbyOrder> {
    orders()
        .get(node)?
        .iter()
        .find(|order| &order.app == app)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standby::types::{StandbyAdmission, StandbyChange};

    fn db() -> AppId {
        AppId::new("db", "default")
    }

    fn state_with_standby() -> crate::council::types::DesiredState {
        let mut state = crate::council::types::DesiredState::default();
        let spec: crate::config::app::AppSpec = toml::from_str(
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[[volumes]]\npath = '/in'\n\
             source = '/srv/in'\n[standby]\nmax_loss = '5m'\n",
        )
        .unwrap();
        state.apps.insert(db(), spec);
        state.scheduling.insert(
            db(),
            vec![crate::meat::types::Placement {
                node_id: NodeId::new("a"),
                resources: crate::meat::types::Resources::default(),
                ordinal: 0,
            }],
        );
        state
            .standbys
            .apply(
                &StandbyChange::Assign {
                    app: db(),
                    home: NodeId::new("a"),
                    ordinal: 0,
                    epoch: 0,
                    node: NodeId::new("b"),
                    fits: true,
                    base: None,
                    reason: None,
                    at_unix_ms: 1,
                },
                &StandbyAdmission {
                    has_standby: true,
                    placed_on: Some(NodeId::new("a")),
                    epoch: 0,
                },
            )
            .unwrap();
        state
    }

    #[test]
    fn the_home_and_the_standby_each_get_the_order_and_nobody_else_does() {
        let state = state_with_standby();
        for node in ["a", "b"] {
            let view = node_view(&state, &NodeId::new(node));
            assert_eq!(view.len(), 1, "{node}");
            let order = &view[0];
            assert_eq!(order.home, NodeId::new("a"));
            assert_eq!(order.node, NodeId::new("b"));
            assert_eq!(order.generation, 1);
            assert_eq!(order.interval_ms, 150_000);
            assert_eq!(order.volumes, vec!["/data".to_string()]);
            assert_eq!(order.epoch, 0);
        }
        assert!(node_view(&state, &NodeId::new("c")).is_empty());
    }

    #[test]
    fn a_cut_is_due_with_none_recorded_or_an_interval_after_the_last() {
        use std::time::Duration;
        let state = state_with_standby();
        let mut order = node_view(&state, &NodeId::new("b")).remove(0);
        assert!(order.due(Some(Duration::ZERO)));
        order.last_cut = Some(StandbyCut {
            name: "g1-1".into(),
            sequence: 1,
            recorded_at_unix_ms: 1_000,
            taken_at_unix_ms: 1_000,
            epoch: 0,
            bytes: 1,
        });
        assert!(!order.due(Some(Duration::from_millis(149_999))));
        assert!(order.due(Some(Duration::from_millis(150_000))));
        // A Bun that has just started copies at once.
        assert!(order.due(None));
        // The home's clock on the cut plays no part.
        order.last_cut.as_mut().unwrap().taken_at_unix_ms = u64::MAX;
        assert!(order.due(Some(Duration::from_millis(150_000))));
    }

    #[test]
    fn the_registry_answers_per_node() {
        let state = state_with_standby();
        let orders = node_view(&state, &NodeId::new("a"));
        record("registry-test-a", &orders);
        assert_eq!(order("registry-test-a", &db()), orders.first().cloned());
        assert_eq!(order("registry-test-other", &db()), None);
        record("registry-test-a", &[]);
        assert_eq!(order("registry-test-a", &db()), None);
    }
}
