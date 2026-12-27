//! The leader's standby loop (#2114).
//!
//! Every node runs [`run_standby_leader`]; only the leader acts. Each round
//! it reads every app with `[standby]`, or with a standby record, from the
//! council, builds its view of the nodes from gossip and the nodes' reports,
//! asks [`crate::standby::place::next`] what each app's standby needs, and
//! writes it. A refused write is a stale plan: the next round plans again
//! from fresh state.
//!
//! How long a node has been dead is this leader's own count, kept in
//! memory and started when it first sees the node dead, as the move loop
//! does. A new leader starts counting again, which only ever delays a
//! re-seed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::config::app::AppSpec;
use crate::council::node::CouncilNode;
use crate::council::types::{CouncilResponse, RaftRequest};
use crate::meat::NodeId;
use crate::meat::types::AppId;
use crate::mustard::membership::MembershipSnapshot;
use crate::mustard::state::NodeState;
use crate::reporting::aggregator::AggregatedState;
use crate::standby::place::{AppView, Candidate, ClusterView, LOST_AFTER};
use crate::standby::{StandbyChange, StandbyRecord};

/// How often the leader looks at its standbys. Placing one is cheap, and
/// nothing about it is urgent to the second.
pub const ROUND_EVERY: Duration = Duration::from_secs(5);

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// When this leader first saw each node dead.
#[derive(Debug, Default)]
pub struct DeadWatch {
    since: HashMap<NodeId, Instant>,
}

impl DeadWatch {
    /// The nodes in `involved` that have been dead (not `Alive` or
    /// `Suspect` in `not_dead`) for [`LOST_AFTER`] as of `now`, counting
    /// from this leader's first sight of each.
    pub fn down(
        &mut self,
        involved: &BTreeSet<NodeId>,
        not_dead: &BTreeSet<NodeId>,
        now: Instant,
    ) -> BTreeSet<NodeId> {
        self.since
            .retain(|node, _| involved.contains(node) && !not_dead.contains(node));
        involved
            .iter()
            .filter(|node| !not_dead.contains(*node))
            .filter(|node| {
                let since = *self.since.entry((*node).clone()).or_insert(now);
                now.saturating_duration_since(since) >= LOST_AFTER
            })
            .cloned()
            .collect()
    }

    /// Forget every count: this node stopped leading.
    pub fn clear(&mut self) {
        self.since.clear();
    }
}

/// Run the leader's standby loop until `shutdown`.
pub async fn run_standby_leader(
    council: Arc<CouncilNode>,
    membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    reports_rx: watch::Receiver<AggregatedState>,
    shutdown: CancellationToken,
) {
    let mut interval = tokio::time::interval(ROUND_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut dead = DeadWatch::default();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        // Copy what's needed out of each borrow in one statement, one
        // borrow at a time (CLAUDE.md, #1273).
        let members: Vec<MembershipSnapshot> = membership_rx.borrow().clone();
        let reports: AggregatedState = reports_rx.borrow().clone();
        leader_round(&council, &members, &reports, &mut dead).await;
    }
}

/// One app a round plans for: its spec (if it still exists), its home (if
/// it's placed) and its standby record (if it has one).
type Planned = (
    AppId,
    Option<AppSpec>,
    Option<NodeId>,
    Option<StandbyRecord>,
);

/// What a round reads from desired state.
struct Desired {
    apps: Vec<Planned>,
    cordoned: BTreeSet<String>,
    retired: BTreeSet<NodeId>,
    held: BTreeMap<NodeId, usize>,
}

/// One round: plan each app's standby and write what changed.
pub async fn leader_round(
    council: &CouncilNode,
    members: &[MembershipSnapshot],
    reports: &AggregatedState,
    dead: &mut DeadWatch,
) {
    // A background loop: a round followers answer late only skips a tick
    // (#1393).
    if !council.is_leader().await {
        dead.clear();
        return;
    }
    let names: Vec<String> = members
        .iter()
        .map(|member| member.node_id.0.clone())
        .collect();
    let desired = council
        .read_desired(|desired| {
            let mut apps: BTreeSet<AppId> = desired
                .apps
                .iter()
                .filter(|(_, spec)| spec.standby.is_some())
                .map(|(app, _)| app.clone())
                .collect();
            apps.extend(desired.standbys.records.keys().cloned());
            let apps = apps
                .into_iter()
                .map(|app| {
                    let spec = desired.apps.get(&app).cloned();
                    let home = desired
                        .scheduling
                        .get(&app)
                        .and_then(|placements| placements.first())
                        .map(|placement| placement.node_id.clone());
                    let record = desired.standbys.get(&app).cloned();
                    (app, spec, home, record)
                })
                .collect();
            let mut held = BTreeMap::new();
            for record in desired.standbys.records.values() {
                if let Some(node) = &record.node {
                    *held.entry(node.clone()).or_insert(0) += 1;
                }
            }
            Desired {
                apps,
                cordoned: names
                    .iter()
                    .filter(|name| desired.cordons.is_cordoned(name))
                    .cloned()
                    .collect(),
                retired: desired
                    .security_state
                    .crl
                    .retired_nodes
                    .keys()
                    .map(|node| NodeId(node.clone()))
                    .collect(),
                held,
            }
        })
        .await;
    if desired.apps.is_empty() {
        dead.clear();
        return;
    }
    let cache = crate::cluster::orchestrate::build_cluster_cache(members, reports);
    let not_dead: BTreeSet<NodeId> = members
        .iter()
        .filter(|member| matches!(member.state, NodeState::Alive | NodeState::Suspect))
        .map(|member| member.node_id.clone())
        .collect();
    let involved: BTreeSet<NodeId> = desired
        .apps
        .iter()
        .filter_map(|(_, _, _, record)| record.as_ref()?.node.clone())
        .collect();
    let mut view = ClusterView {
        candidates: BTreeMap::new(),
        down: dead.down(&involved, &not_dead, Instant::now()),
        retired: desired.retired,
        held: desired.held,
    };
    let now = now_unix_ms();
    let mut changes = Vec::new();
    for (app, spec, home, record) in &desired.apps {
        let requests = spec
            .as_ref()
            .map(crate::meat::admission::app_requests)
            .unwrap_or_default();
        view.candidates = cache
            .nodes()
            .map(|node| {
                (
                    node.node_id.clone(),
                    Candidate {
                        node: node.node_id.clone(),
                        labels: node.labels.clone(),
                        ready: node.ready,
                        snapshots: node.capabilities.volume_snapshots,
                        cordoned: desired.cordoned.contains(&node.node_id.0),
                        retired: false,
                        fits: node.can_fit(&requests),
                    },
                )
            })
            .collect();
        let change = crate::standby::place::next(
            AppView {
                app,
                spec: spec.as_ref(),
                home: home.as_ref(),
                record: record.as_ref(),
            },
            &view,
            now,
        );
        if let Some(change) = change {
            // Count the new holder at once, so two apps assigned in one
            // round spread like two rounds would.
            if let StandbyChange::Assign { node, .. } = &change {
                *view.held.entry(node.clone()).or_insert(0) += 1;
            }
            changes.push(change);
        }
    }
    for change in changes {
        let described = describe(&change);
        match council
            .write_within(
                Duration::from_secs(3),
                RaftRequest::Standby(Box::new(change)),
            )
            .await
        {
            Ok(CouncilResponse::Refused { reason }) => {
                crate::diag!("standby: refused {described}: {reason}");
            }
            Ok(_) => crate::diag!("standby: {described}"),
            Err(error) => {
                crate::diag!("standby: could not write {described}: {error}");
                return;
            }
        }
    }
}

/// One line for the node's log.
pub fn describe(change: &StandbyChange) -> String {
    match change {
        StandbyChange::Assign {
            app,
            home,
            node,
            reason,
            ..
        } => match reason {
            Some(reason) => format!("{app}'s standby goes to {node}, from {home}: {reason}"),
            None => format!("{app}'s standby goes to {node}, from {home}"),
        },
        StandbyChange::Cut { app, node, cut, .. } => {
            format!("{app}'s standby on {node} holds cut {}", cut.name)
        }
        StandbyChange::Lose { app, reason, .. } => format!("{app} has no standby: {reason}"),
        StandbyChange::Clear { app } => format!("{app}'s standby record is cleared"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(names: &[&str]) -> BTreeSet<NodeId> {
        names.iter().map(|name| NodeId((*name).into())).collect()
    }

    #[test]
    fn a_node_counts_as_down_only_after_the_bound_in_this_leaders_view() {
        let mut watch = DeadWatch::default();
        let start = Instant::now();
        let involved = nodes(&["b", "c"]);
        let alive = nodes(&["c"]);
        assert!(watch.down(&involved, &alive, start).is_empty());
        assert!(
            watch
                .down(
                    &involved,
                    &alive,
                    start + LOST_AFTER - Duration::from_secs(1)
                )
                .is_empty()
        );
        assert_eq!(
            watch.down(&involved, &alive, start + LOST_AFTER),
            nodes(&["b"])
        );
        // Back alive: the count starts again from its next death.
        let back = nodes(&["b", "c"]);
        assert!(watch.down(&involved, &back, start + LOST_AFTER).is_empty());
        assert!(
            watch
                .down(
                    &involved,
                    &alive,
                    start + LOST_AFTER * 2 - Duration::from_secs(1)
                )
                .is_empty()
        );
        watch.clear();
        assert!(
            watch
                .down(&involved, &alive, start + LOST_AFTER * 3)
                .is_empty()
        );
    }

    #[test]
    fn describe_names_the_app_the_node_and_why() {
        let line = describe(&StandbyChange::Assign {
            app: AppId::new("db", "default"),
            home: NodeId("a".into()),
            node: NodeId("c".into()),
            reason: Some("b was retired".into()),
            at_unix_ms: 1,
        });
        assert_eq!(
            line,
            "default/db's standby goes to c, from a: b was retired"
        );
    }
}
