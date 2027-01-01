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
    /// The app's `max_loss`, in milliseconds: the home reports its copy's
    /// age against it.
    pub max_loss_ms: u64,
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
    /// The name of the app's newest whole cut of any generation, when this
    /// order's standby holds it: the copy a failover would use, which the
    /// standby's prune keeps whatever generation it's of.
    pub keep_cut: Option<String>,
    /// The app runs on a new volume, elsewhere or in place, and the copy is
    /// kept for the old one: copy nothing until the operator applies
    /// `[standby]` again ([`super::StandbyRecord::held_back`]).
    pub held_back: bool,
}

impl StandbyOrder {
    /// Whether a new cut is due, given how long ago this standby asked for
    /// the last one it received whole (`None`: not since its Bun started).
    /// It's measured on the standby's own monotonic clock, never against
    /// the time the home's clock put on the cut (review of #3268): a cut is
    /// due when none is recorded, when this node hasn't received one since
    /// it started, or an interval after it asked for the last it received
    /// (#3385), so the sending time isn't added to every copy's age.
    pub fn due(&self, since_last_asked: Option<std::time::Duration>) -> bool {
        self.last_cut.is_none()
            || since_last_asked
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
            let keep_cut = record
                .last_whole_cut
                .as_ref()
                .filter(|whole| whole.node == standby)
                .map(|whole| whole.cut.name.clone());
            Some(StandbyOrder {
                app: record.app.clone(),
                home: record.home.clone(),
                node: standby,
                generation: record.generation,
                interval_ms: u64::try_from(standby_spec.copy_interval().as_millis())
                    .unwrap_or(u64::MAX),
                max_loss_ms: standby_spec.max_loss.as_millis(),
                epoch,
                volumes: spec
                    .volumes
                    .iter()
                    .filter(|volume| volume.source.is_none())
                    .map(|volume| volume.path.display().to_string())
                    .collect(),
                last_cut: record.last_cut.clone(),
                base: record.base.clone(),
                keep_cut,
                held_back: record.held_back(),
            })
        })
        .collect()
}

/// What the leader says about the cluster's standbys besides a node's
/// orders (review of #3288): which copies must stay wherever they are, and
/// what the standbys this node is the home of look like, lost ones
/// included, for its gauges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyStanding {
    /// Every app with `[standby]` whose standby holds no recorded whole
    /// cut of its current generation: one being placed or seeded, or lost;
    /// and every one started afresh, whose standby keeps the old volume's
    /// last copy ([`super::StandbyRecord::new_volume_on`]).
    /// A node keeps any cuts it received of these, even when it's in no
    /// order of them, since they may be the only copy left. A node deletes
    /// the received cuts of an app in none of its orders only when the app
    /// isn't listed here: the app is gone, has no `[standby]`, or another
    /// node holds a recorded whole cut of the current generation.
    pub unsettled: Vec<AppId>,
    /// Every standby this node is the home of, lost ones too.
    pub homes: Vec<HomeStandby>,
}

/// One standby, as its home writes it into its metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeStandby {
    /// The app.
    pub app: AppId,
    /// Where it stands.
    pub phase: StandbyPhase,
    /// The app's `max_loss`, in milliseconds.
    pub max_loss_ms: u64,
    /// When this generation was assigned, or the standby lost, on the
    /// leader's clock.
    pub assigned_at_unix_ms: u64,
    /// When the home took the newest recorded cut, clamped to the leader's
    /// clock, if one is recorded.
    pub taken_at_unix_ms: Option<u64>,
    /// The app was started afresh on this node with a new volume, after
    /// its old home was written off, and its standby keeps the last copy
    /// of the old one ([`super::StandbyRecord::new_volume_on`]).
    /// This node writes the gauges then: the old home is gone.
    pub new_volume: bool,
    /// The node whose volume was made again in place, when that's why the
    /// copy is held back ([`super::StandbyRecord::new_volume_in_place`]).
    pub in_place_at: Option<NodeId>,
}

/// Where `app`'s first replica is placed now, and at what ownership
/// epoch.
pub fn placed(state: &crate::council::types::DesiredState, app: &AppId) -> Option<(NodeId, u64)> {
    let placement = state.scheduling.get(app)?.first()?;
    let epoch = state.moves.epoch(&crate::moves::Replica {
        app: app.clone(),
        ordinal: placement.ordinal,
    });
    Some((placement.node_id.clone(), epoch))
}

/// What the leader tells `node` about the cluster's standbys besides its
/// orders, from desired state.
pub fn standing(state: &crate::council::types::DesiredState, node: &NodeId) -> StandbyStanding {
    let unsettled = state
        .apps
        .iter()
        .filter(|(_, spec)| spec.standby.is_some())
        .filter(|(app, _)| {
            state
                .standbys
                .get(app)
                .is_none_or(|record| record.new_volume_on.is_some() || !record.settled())
        })
        .map(|(app, _)| app.clone())
        .collect();
    let homes = state
        .standbys
        .records
        .values()
        .filter_map(|record| {
            // Started afresh elsewhere, its home is wherever it runs now.
            let home = match &record.new_volume_on {
                Some(_) => placed(state, &record.app)?.0,
                None => record.home.clone(),
            };
            if &home != node {
                return None;
            }
            let standby = state.apps.get(&record.app)?.standby.as_ref()?;
            Some(HomeStandby {
                app: record.app.clone(),
                phase: record.phase,
                max_loss_ms: standby.max_loss.as_millis(),
                assigned_at_unix_ms: record.assigned_at_unix_ms,
                taken_at_unix_ms: record.last_cut.as_ref().map(|cut| cut.taken_at_unix_ms),
                new_volume: record.held_back(),
                in_place_at: record
                    .new_volume_in_place
                    .as_ref()
                    .map(|held| held.node.clone()),
            })
        })
        .collect();
    StandbyStanding { unsettled, homes }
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
                    volumes: vec!["/data".to_string()],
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
            volume_ids: Default::default(),
        });
        assert!(!order.due(Some(Duration::from_millis(149_999))));
        assert!(order.due(Some(Duration::from_millis(150_000))));
        // A Bun that has just started copies at once.
        assert!(order.due(None));
        // The home's clock on the cut plays no part.
        order.last_cut.as_mut().unwrap().taken_at_unix_ms = u64::MAX;
        assert!(order.due(Some(Duration::from_millis(150_000))));
    }

    /// Review of #3288: an app is unsettled from its `[standby]` until a
    /// whole cut of the current generation is recorded, and again when the
    /// leader replaces the standby or loses it; the home sees its own
    /// standbys, lost ones included, and nobody else's.
    #[test]
    fn copies_stay_until_another_node_holds_a_recorded_whole_cut() {
        let mut state = state_with_standby();
        let a = NodeId::new("a");
        let on_a = StandbyAdmission {
            has_standby: true,
            placed_on: Some(a.clone()),
            epoch: 0,
            volumes: vec!["/data".to_string()],
        };
        assert_eq!(standing(&state, &NodeId::new("c")).unsettled, vec![db()]);
        state
            .standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: NodeId::new("b"),
                    cut: StandbyCut {
                        name: "g1-1".into(),
                        sequence: 1,
                        recorded_at_unix_ms: 0,
                        taken_at_unix_ms: 7,
                        epoch: 0,
                        bytes: 1,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 9,
                },
                &on_a,
            )
            .unwrap();
        let settled = standing(&state, &a);
        assert!(settled.unsettled.is_empty());
        assert_eq!(settled.homes.len(), 1);
        assert_eq!(settled.homes[0].taken_at_unix_ms, Some(7));
        assert_eq!(settled.homes[0].max_loss_ms, 300_000);
        assert!(standing(&state, &NodeId::new("b")).homes.is_empty());

        // Replaced: c seeds a new generation, and b's copy is all there is.
        state
            .standbys
            .apply(
                &StandbyChange::Assign {
                    app: db(),
                    home: a.clone(),
                    ordinal: 0,
                    epoch: 0,
                    node: NodeId::new("c"),
                    fits: true,
                    base: None,
                    reason: Some("b has been dead for 2m".into()),
                    at_unix_ms: 20,
                },
                &on_a,
            )
            .unwrap();
        assert_eq!(standing(&state, &NodeId::new("b")).unsettled, vec![db()]);

        // Lost: no node at all.
        state
            .standbys
            .apply(
                &StandbyChange::Lose {
                    app: db(),
                    home: a.clone(),
                    ordinal: 0,
                    epoch: 0,
                    reason: "no other node is ready".into(),
                    at_unix_ms: 30,
                },
                &on_a,
            )
            .unwrap();
        let lost = standing(&state, &a);
        assert_eq!(lost.unsettled, vec![db()]);
        assert_eq!(lost.homes[0].phase, StandbyPhase::Lost);
        assert_eq!(lost.homes[0].assigned_at_unix_ms, 30);

        // Written off: the app starts afresh on c at the same epoch. b's
        // whole cut is the only copy, the record says so, and c writes the
        // gauges, since a is gone.
        let c = NodeId::new("c");
        state.scheduling.get_mut(&db()).unwrap()[0].node_id = c.clone();
        state.standbys.note_placement(&db(), &c, 0, &state.moves);
        assert_eq!(standing(&state, &c).unsettled, vec![db()]);
        let pinned = standing(&state, &NodeId::new("c")).homes;
        assert_eq!(pinned.len(), 1);
        assert!(pinned[0].new_volume);
        assert!(standing(&state, &a).homes.is_empty());
        // #3453: held, it's never released, not even to a node the record
        // doesn't name while the one it names holds the recorded cut.
        let record = state.standbys.records.get_mut(&db()).unwrap();
        record.generation = record.last_whole_cut.as_ref().unwrap().generation;
        record.node = Some(NodeId::new("b"));
        assert!(record.settled());
        assert_eq!(standing(&state, &c).unsettled, vec![db()]);

        // No [standby] any more, or no app: nothing to keep.
        state.apps.get_mut(&db()).unwrap().standby = None;
        assert!(standing(&state, &a).unsettled.is_empty());
        assert!(standing(&state, &a).homes.is_empty());
    }

    /// Follow-up to #3288: the standby's order names the app's last whole
    /// cut while it holds it, and says when the copy is held back, in
    /// place or elsewhere.
    #[test]
    fn the_order_names_the_kept_cut_and_whether_copying_is_held_back() {
        let mut state = state_with_standby();
        let on_a = StandbyAdmission {
            has_standby: true,
            placed_on: Some(NodeId::new("a")),
            epoch: 0,
            volumes: vec!["/data".to_string()],
        };
        let cut = |sequence: u64, id: &str| StandbyCut {
            name: format!("g1-{sequence}"),
            sequence,
            recorded_at_unix_ms: 0,
            taken_at_unix_ms: 7,
            epoch: 0,
            bytes: 1,
            volume_ids: std::collections::BTreeMap::from([("/data".to_string(), id.to_string())]),
        };
        let report = |sequence, id| StandbyChange::Cut {
            app: db(),
            generation: 1,
            node: NodeId::new("b"),
            cut: cut(sequence, id),
            at_unix_ms: 9,
        };
        state.standbys.apply(&report(1, "v1"), &on_a).unwrap();
        let order = node_view(&state, &NodeId::new("b")).remove(0);
        assert_eq!(order.keep_cut.as_deref(), Some("g1-1"));
        assert!(!order.held_back);

        // a's volume made again in place.
        assert!(matches!(
            state.standbys.apply(&report(2, "v2"), &on_a),
            Ok(crate::standby::StandbyApplied::HeldBack(_))
        ));
        let order = node_view(&state, &NodeId::new("b")).remove(0);
        assert!(order.held_back);
        assert_eq!(order.keep_cut.as_deref(), Some("g1-1"));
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
