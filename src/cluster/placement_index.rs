//! The leader's per-node view of where apps are placed (#1412).
//!
//! Every node's placement reconciler polls the leader's
//! `/v1/placements/{node}` every couple of seconds: at 1,000 nodes that is
//! about 500 polls a second. Each answer used to walk every app's
//! placements and plan the rollout release of every node an app is placed
//! on, only to keep the one node's part. That is O(nodes × apps) for one
//! poll, so the leader's cost grew with the square of the fleet.
//!
//! [`PlacementIndex`] does the cluster-wide work once per change instead of
//! once per poll. It keeps two things, each rebuilt only when what it was
//! built from changes:
//!
//! - which apps, and which of their ordinals, each node runs, rebuilt when
//!   the committed `scheduling` changes;
//! - for each app whose spec is rolling out, the nodes that hold on the
//!   last rolled-out spec, rebuilt when the specs, the placements, the
//!   rollout records or the aggregated reports change, or when a report
//!   it read goes stale.
//!
//! A poll then costs only that node's own apps. The answer is the one the
//! old per-poll computation gave; a property test holds the two side by
//! side.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use tokio::sync::watch;
use tokio::time::Instant;

use crate::cluster::orchestrate::NodeAssignment;
use crate::cluster::rollout::{self, NodeShare, Release};
use crate::config::app::AppSpec;
use crate::council::types::{DesiredState, Shared};
use crate::meat::deploy_types::AppRollouts;
use crate::meat::{AppId, NodeId, Placement};
use crate::reporting::aggregator::AggregatedState;

/// The parts of the desired state a node's placements come from. Each is a
/// shared, copy-on-write collection, so taking them out of the state
/// machine copies three pointers, not the cluster's placements.
#[derive(Debug, Clone)]
pub struct PlacementInputs {
    /// Every app's current spec.
    pub apps: Shared<HashMap<AppId, AppSpec>>,
    /// Every app's placements.
    pub scheduling: Shared<HashMap<AppId, Vec<Placement>>>,
    /// Every app's rollout record.
    pub rollouts: Shared<HashMap<AppId, AppRollouts>>,
    /// The apps a council recovery holds, and on which nodes (#3309).
    /// Almost always empty, so copying it per poll costs nothing.
    pub volume_holds: BTreeSet<crate::council::types::VolumeHold>,
}

impl PlacementInputs {
    /// The placement inputs of `desired`.
    pub fn of(desired: &DesiredState) -> Self {
        Self {
            apps: desired.apps.clone(),
            scheduling: desired.scheduling.clone(),
            rollouts: desired.rollouts.clone(),
            volume_holds: desired.volume_holds.clone(),
        }
    }
}

/// Answers "what does this node run?" for the leader's placement polls,
/// doing the cluster-wide part once per change rather than once per poll.
///
/// Change detection compares pointers: the index keeps a clone of each
/// shared collection it was built from, and the state machine changes a
/// shared collection by copying it first whenever anyone else holds it
/// (`Arc::make_mut`). So a changed collection always has a new address, and
/// the old one can't be reused while the index holds it.
pub struct PlacementIndex {
    /// The leader's aggregated reports; `None` standalone, where nothing
    /// is held.
    reports_rx: Option<watch::Receiver<AggregatedState>>,
    nodes: Option<NodeIndex>,
    holds: Option<Holds>,
}

/// Which apps each node runs, and which ordinals of each.
struct NodeIndex {
    built_from: Shared<HashMap<AppId, Vec<Placement>>>,
    /// Per node, its apps in `scheduling`'s iteration order, each with its
    /// ordinals lowest first.
    by_node: HashMap<NodeId, Vec<(AppId, Vec<u32>)>>,
}

/// The nodes each rolling app holds back, as of one reports snapshot.
struct Holds {
    built_from: PlacementInputs,
    /// When the first report this read as fresh turns stale. Freshness
    /// changes with time, not only with a new snapshot.
    valid_until: Option<Instant>,
    held: HashMap<AppId, HeldApp>,
}

/// One rolling app's held nodes and the spec they hold on.
struct HeldApp {
    /// The spec nodes held on the previous version get, when any is.
    spec: Option<AppSpec>,
    /// The held nodes, and whether each is held on the previous version or
    /// on the current one as a first placement only (#3081).
    nodes: HashMap<NodeId, HeldOn>,
}

/// What a held node is handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldOn {
    Previous,
    FirstPlacement,
}

impl PlacementIndex {
    /// An empty index that reads reports from `reports_rx`.
    pub fn new(reports_rx: Option<watch::Receiver<AggregatedState>>) -> Self {
        Self {
            reports_rx,
            nodes: None,
            holds: None,
        }
    }

    /// The apps `inputs` place on `node`, each with the spec the node
    /// should run. A spec change reaches nodes one at a time (#692): until
    /// the rollout reaches this node, it's held on the app's last fully
    /// rolled-out spec. Without reports to read progress from, nothing is
    /// held. `now` judges report freshness.
    pub fn node_assignments(
        &mut self,
        inputs: &PlacementInputs,
        node: &NodeId,
        now: Instant,
    ) -> Vec<NodeAssignment> {
        self.refresh(inputs, now);
        let Some(apps) = self
            .nodes
            .as_ref()
            .and_then(|index| index.by_node.get(node))
        else {
            return Vec::new();
        };
        apps.iter()
            .filter_map(|(app_id, ordinals)| {
                // A deleted spec's placements lag briefly.
                let spec = inputs.apps.get(app_id)?;
                let held = self
                    .holds
                    .as_ref()
                    .and_then(|holds| holds.held.get(app_id))
                    .and_then(|held| Some((held, *held.nodes.get(node)?)));
                let (spec, held) = match held {
                    Some((held, HeldOn::Previous)) => (held.spec.clone()?, true),
                    Some((_, HeldOn::FirstPlacement)) => (spec.clone(), true),
                    None => (spec.clone(), false),
                };
                Some(NodeAssignment {
                    name: app_id.name.clone(),
                    namespace: app_id.namespace.clone(),
                    ordinals: ordinals.clone(),
                    spec,
                    held,
                    existing_volumes_only:
                        crate::cluster::volume_hold::starts_on_existing_volumes_only(
                            &inputs.volume_holds,
                            app_id,
                            node,
                        ),
                })
            })
            .collect()
    }

    /// Rebuild whatever `inputs`, the reports or `now` have outdated.
    fn refresh(&mut self, inputs: &PlacementInputs, now: Instant) {
        let nodes_current = self
            .nodes
            .as_ref()
            .is_some_and(|index| Shared::ptr_eq(&index.built_from, &inputs.scheduling));
        if !nodes_current {
            self.nodes = Some(NodeIndex::build(&inputs.scheduling));
        }
        let Some(reports_rx) = self.reports_rx.as_mut() else {
            return;
        };
        // A closed channel keeps its last value, so it never changes again.
        let reports_changed = reports_rx.has_changed().unwrap_or(false);
        let holds_current = !reports_changed
            && self
                .holds
                .as_ref()
                .is_some_and(|holds| holds.is_current(inputs, now));
        if !holds_current {
            self.holds = Some(Holds::build(inputs, reports_rx, now));
        }
    }
}

impl NodeIndex {
    fn build(scheduling: &Shared<HashMap<AppId, Vec<Placement>>>) -> Self {
        let mut by_node: HashMap<NodeId, Vec<(AppId, Vec<u32>)>> = HashMap::new();
        for (app_id, placements) in scheduling.iter() {
            let mut ordinals: HashMap<&NodeId, Vec<u32>> = HashMap::new();
            for placement in placements {
                ordinals
                    .entry(&placement.node_id)
                    .or_default()
                    .push(placement.ordinal);
            }
            for (node, mut ordinals) in ordinals {
                ordinals.sort_unstable();
                by_node
                    .entry(node.clone())
                    .or_default()
                    .push((app_id.clone(), ordinals));
            }
        }
        Self {
            built_from: scheduling.clone(),
            by_node,
        }
    }
}

impl Holds {
    fn is_current(&self, inputs: &PlacementInputs, now: Instant) -> bool {
        Shared::ptr_eq(&self.built_from.apps, &inputs.apps)
            && Shared::ptr_eq(&self.built_from.scheduling, &inputs.scheduling)
            && Shared::ptr_eq(&self.built_from.rollouts, &inputs.rollouts)
            && self.valid_until.is_none_or(|until| now < until)
    }

    fn build(
        inputs: &PlacementInputs,
        reports_rx: &mut watch::Receiver<AggregatedState>,
        now: Instant,
    ) -> Self {
        // Which apps are rolling comes from the desired state alone; in
        // steady state none is, and no report is read.
        let rolling: Vec<(&AppId, &AppSpec, BTreeMap<NodeId, usize>)> = inputs
            .scheduling
            .iter()
            .filter_map(|(app_id, placements)| {
                let spec = inputs.apps.get(app_id)?;
                if !rollout::may_gate(spec, inputs.rollouts.get(app_id)) {
                    return None;
                }
                let mut placed: BTreeMap<NodeId, usize> = BTreeMap::new();
                for placement in placements {
                    *placed.entry(placement.node_id.clone()).or_default() += 1;
                }
                Some((app_id, spec, placed))
            })
            .collect();
        // Copy each rolling app's shares out of the reports in one borrow,
        // and plan from the copies once it's dropped.
        let (shares, valid_until) = {
            let reports = reports_rx.borrow_and_update();
            let shares: Vec<BTreeMap<NodeId, NodeShare>> = rolling
                .iter()
                .map(|(app_id, _, placed)| {
                    placed
                        .iter()
                        .map(|(node, count)| {
                            let share = rollout::node_share(&reports, node, app_id, *count, now);
                            (node.clone(), share)
                        })
                        .collect()
                })
                .collect();
            let valid_until = rolling
                .iter()
                .flat_map(|(_, _, placed)| placed.keys())
                .filter_map(|node| reports.receive_deadlines.get(node))
                .filter(|deadline| **deadline > now)
                .min()
                .copied();
            (shares, valid_until)
        };
        let held = rolling
            .iter()
            .zip(&shares)
            .filter_map(|((app_id, spec, _), shares)| {
                let plan = rollout::plan_release(spec, inputs.rollouts.get(*app_id), shares);
                let mut previous = None;
                let nodes: HashMap<NodeId, HeldOn> = plan
                    .into_iter()
                    .filter_map(|(node, release)| match release {
                        Release::Hold(spec) => {
                            previous = Some(spec);
                            Some((node, HeldOn::Previous))
                        }
                        Release::FirstPlacement => Some((node, HeldOn::FirstPlacement)),
                        Release::Desired => None,
                    })
                    .collect();
                if nodes.is_empty() {
                    return None;
                }
                let spec = previous.cloned();
                Some(((*app_id).clone(), HeldApp { spec, nodes }))
            })
            .collect();
        Self {
            built_from: inputs.clone(),
            valid_until,
            held,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use proptest::prelude::*;

    use super::*;
    use crate::meat::Resources;
    use crate::meat::deploy_types::{
        ClusterRollout, NodeStep, RolloutBudget, RolloutFailure, RolloutKind, rollout_fingerprint,
    };
    use crate::reporting::types::{
        AppResourceUsage, ReportHealthStatus, ResourceUsage, RolloutReport, RunningApp, StateReport,
    };

    /// The per-poll computation `placements_handler` ran before #1412,
    /// kept as the oracle the index must agree with.
    fn node_assignments_oracle(
        desired: &DesiredState,
        reports: Option<&AggregatedState>,
        node: &NodeId,
        now: Instant,
    ) -> Vec<NodeAssignment> {
        let mut apps = Vec::new();
        for (app_id, placements) in &desired.scheduling {
            let mut ordinals: Vec<u32> = placements
                .iter()
                .filter(|p| &p.node_id == node)
                .map(|p| p.ordinal)
                .collect();
            if ordinals.is_empty() {
                continue;
            }
            ordinals.sort_unstable();
            let Some(spec) = desired.apps.get(app_id) else {
                continue; // spec deleted; placements lag briefly
            };
            let release = reports.and_then(|reports| {
                let shares = crate::cluster::rollout::app_shares(desired, reports, app_id, now);
                crate::cluster::rollout::plan_release(spec, desired.rollouts.get(app_id), &shares)
                    .remove(node)
            });
            let (spec, held) = match release {
                Some(crate::cluster::rollout::Release::Hold(previous)) => (previous.clone(), true),
                Some(crate::cluster::rollout::Release::FirstPlacement) => (spec.clone(), true),
                _ => (spec.clone(), false),
            };
            apps.push(NodeAssignment {
                name: app_id.name.clone(),
                namespace: app_id.namespace.clone(),
                ordinals,
                spec,
                held,
                existing_volumes_only: crate::cluster::volume_hold::starts_on_existing_volumes_only(
                    &desired.volume_holds,
                    app_id,
                    node,
                ),
            });
        }
        apps
    }

    const NODES: [&str; 5] = ["n0", "n1", "n2", "n3", "n4"];
    const APPS: [&str; 3] = ["a0", "a1", "a2"];
    const IMAGES: [&str; 3] = ["web:v1", "web:v2", "web:v3"];

    fn spec(image: usize) -> AppSpec {
        toml::from_str(&format!("image = {:?}\nreplicas = 3\n", IMAGES[image])).unwrap()
    }

    fn app(index: usize) -> AppId {
        AppId::new(APPS[index], "default")
    }

    /// One app in a generated desired state.
    #[derive(Debug, Clone)]
    struct AppCase {
        spec: Option<usize>,
        placements: Vec<(usize, u32)>,
        released: Vec<usize>,
        failed: Option<usize>,
        /// Steps in flight (#1776): a node, and the image it rolls to.
        steps: Vec<(usize, usize)>,
    }

    /// One node's report in a generated reports snapshot.
    #[derive(Debug, Clone)]
    struct ReportCase {
        running: Vec<(usize, u8)>,
        converged: Vec<(usize, usize)>,
        stale: bool,
        /// Receive deadline, in seconds after the start of the test.
        deadline_secs: u64,
    }

    fn app_case() -> impl Strategy<Value = AppCase> {
        (
            proptest::option::weighted(0.9, 0..IMAGES.len()),
            proptest::collection::vec((0..NODES.len(), 0u32..8), 0..7),
            proptest::collection::vec(0..IMAGES.len(), 0..3),
            proptest::option::weighted(0.3, 0..IMAGES.len()),
            proptest::collection::vec((0..NODES.len(), 0..IMAGES.len()), 0..3),
        )
            .prop_map(|(spec, placements, released, failed, steps)| AppCase {
                spec,
                placements,
                released,
                failed,
                steps,
            })
    }

    fn report_case() -> impl Strategy<Value = ReportCase> {
        (
            proptest::collection::vec((0..APPS.len(), 0u8..3), 0..4),
            proptest::collection::vec((0..APPS.len(), 0..IMAGES.len()), 0..3),
            proptest::bool::weighted(0.2),
            0u64..40,
        )
            .prop_map(|(running, converged, stale, deadline_secs)| ReportCase {
                running,
                converged,
                stale,
                deadline_secs,
            })
    }

    fn desired_state(apps: &[AppCase]) -> DesiredState {
        let mut desired = DesiredState::default();
        for (index, case) in apps.iter().enumerate() {
            let id = app(index);
            if let Some(image) = case.spec {
                desired.apps.insert(id.clone(), spec(image));
            }
            desired.scheduling.insert(
                id.clone(),
                case.placements
                    .iter()
                    .map(|(node, ordinal)| Placement {
                        node_id: NodeId::new(NODES[*node]),
                        resources: Resources::default(),
                        ordinal: *ordinal,
                    })
                    .collect(),
            );
            if !case.released.is_empty() || case.failed.is_some() || !case.steps.is_empty() {
                let mut rollouts = AppRollouts::default();
                if let (Some(image), false) = (case.spec, case.steps.is_empty()) {
                    rollouts.active = Some(ClusterRollout {
                        id: 1,
                        fingerprint: rollout_fingerprint(&spec(image)),
                        image: None,
                        kind: RolloutKind::Deploy,
                        budget: RolloutBudget {
                            max_surge: 1,
                            max_unavailable: 0,
                        },
                        started_at_unix_ms: 0,
                        steps: case
                            .steps
                            .iter()
                            .map(|(node, image)| NodeStep {
                                node: NODES[*node].into(),
                                fingerprint: rollout_fingerprint(&spec(*image)),
                                surge: 1,
                                unavailable: 0,
                                granted_at_unix_ms: 0,
                                finished_at_unix_ms: None,
                            })
                            .collect(),
                        steps_dropped: 0,
                        outcome: None,
                        finished_at_unix_ms: None,
                    });
                }
                for image in &case.released {
                    rollouts.release(&spec(*image));
                }
                rollouts.failed = case.failed.map(|image| RolloutFailure {
                    fingerprint: rollout_fingerprint(&spec(image)),
                    node: "n0".into(),
                    reason: "test".into(),
                    at_unix_ms: 0,
                });
                desired.rollouts.insert(id, rollouts);
            }
        }
        desired
    }

    fn health(code: u8) -> ReportHealthStatus {
        match code {
            0 => ReportHealthStatus::Healthy,
            1 => ReportHealthStatus::Starting,
            _ => ReportHealthStatus::Unhealthy {
                consecutive_failures: 3,
            },
        }
    }

    fn report(node: &NodeId, case: &ReportCase) -> StateReport {
        StateReport {
            node_id: node.clone(),
            timestamp: SystemTime::now(),
            running_apps: case
                .running
                .iter()
                .enumerate()
                .map(|(instance, (app_index, code))| RunningApp {
                    execution: None,
                    app_name: APPS[*app_index].into(),
                    namespace: "default".into(),
                    instance_id: instance as u32,
                    image: "web".into(),
                    port: None,
                    health_status: health(*code),
                    uptime: Duration::ZERO,
                    resource_usage: AppResourceUsage::default(),
                })
                .collect(),
            cached_specs: Vec::new(),
            rollouts: case
                .converged
                .iter()
                .map(|(app_index, image)| RolloutReport {
                    app_name: APPS[*app_index].into(),
                    namespace: "default".into(),
                    fingerprint: rollout_fingerprint(&spec(*image)),
                })
                .collect(),
            resource_usage: ResourceUsage::default(),
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
            event_log: Vec::new(),
            has_buildah: false,
        }
    }

    fn aggregated(reports: &[Option<ReportCase>], start: Instant) -> AggregatedState {
        let mut state = AggregatedState::default();
        for (index, case) in reports.iter().enumerate() {
            let Some(case) = case else { continue };
            let node = NodeId::new(NODES[index]);
            state.reports.insert(node.clone(), report(&node, case));
            state.receive_deadlines.insert(
                node.clone(),
                start + Duration::from_secs(case.deadline_secs),
            );
            if case.stale {
                state.stale_nodes.insert(node);
            }
        }
        state
    }

    /// The index's answers are comparable as JSON: `NodeAssignment` has no
    /// `PartialEq`.
    fn json(assignments: &[NodeAssignment]) -> serde_json::Value {
        serde_json::to_value(assignments).unwrap()
    }

    /// One step of a generated history: a desired state, a reports
    /// snapshot, and how far the clock has moved.
    #[derive(Debug, Clone)]
    struct Step {
        apps: Vec<AppCase>,
        reports: Vec<Option<ReportCase>>,
        /// Seconds after the start of the test.
        at_secs: u64,
        /// Keep the previous step's desired state (same pointers).
        same_desired: bool,
        /// Keep the previous step's reports (no publish).
        same_reports: bool,
    }

    fn step() -> impl Strategy<Value = Step> {
        (
            proptest::collection::vec(app_case(), APPS.len()),
            proptest::collection::vec(proptest::option::weighted(0.8, report_case()), NODES.len()),
            0u64..45,
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(apps, reports, at_secs, same_desired, same_reports)| Step {
                    apps,
                    reports,
                    at_secs,
                    same_desired,
                    same_reports,
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Over a history of desired states, report snapshots and clock
        /// times, one long-lived index answers every node exactly as the
        /// old per-poll computation did.
        #[test]
        fn index_answers_as_the_per_poll_computation_did(
            steps in proptest::collection::vec(step(), 1..6),
        ) {
            let start = Instant::now();
            let (reports_tx, reports_rx) = watch::channel(AggregatedState::default());
            let mut index = PlacementIndex::new(Some(reports_rx));
            let mut without_reports = PlacementIndex::new(None);
            let mut desired = DesiredState::default();
            let mut at_secs = 0;
            for (position, step) in steps.iter().enumerate() {
                if position == 0 || !step.same_desired {
                    desired = desired_state(&step.apps);
                }
                if position == 0 || !step.same_reports {
                    reports_tx.send_replace(aggregated(&step.reports, start));
                }
                // The clock only moves forward.
                at_secs = at_secs.max(step.at_secs);
                let now = start + Duration::from_secs(at_secs);
                let inputs = PlacementInputs::of(&desired);
                let reports = reports_tx.borrow().clone();
                for name in NODES.iter().chain(["absent"].iter()) {
                    let node = NodeId::new(*name);
                    prop_assert_eq!(
                        json(&index.node_assignments(&inputs, &node, now)),
                        json(&node_assignments_oracle(&desired, Some(&reports), &node, now)),
                        "node {} at step {}", name, position
                    );
                    prop_assert_eq!(
                        json(&without_reports.node_assignments(&inputs, &node, now)),
                        json(&node_assignments_oracle(&desired, None, &node, now)),
                        "node {} without reports at step {}", name, position
                    );
                }
            }
        }
    }

    /// One app placed on two nodes, rolling from v1 to v2.
    fn rolling_cluster() -> DesiredState {
        desired_state(&[AppCase {
            spec: Some(1),
            placements: vec![(0, 0), (1, 1)],
            released: vec![0],
            failed: None,
            steps: Vec::new(),
        }])
    }

    #[test]
    fn a_node_holds_until_the_leader_grants_it_a_step() {
        let start = Instant::now();
        // The leader has granted n0 a step to v2 (#1776).
        let desired = desired_state(&[AppCase {
            spec: Some(1),
            placements: vec![(0, 0), (1, 1)],
            released: vec![0],
            failed: None,
            steps: vec![(0, 1)],
        }]);
        // Both nodes run v1 healthy: n0 has its step and n1 holds on v1.
        let on_v1 = ReportCase {
            running: vec![(0, 0)],
            converged: vec![(0, 0)],
            stale: false,
            deadline_secs: 60,
        };
        let (_tx, rx) = watch::channel(aggregated(&[Some(on_v1.clone()), Some(on_v1)], start));
        let mut index = PlacementIndex::new(Some(rx));
        let inputs = PlacementInputs::of(&desired);
        let n0 = index.node_assignments(&inputs, &NodeId::new("n0"), start);
        let n1 = index.node_assignments(&inputs, &NodeId::new("n1"), start);
        assert!(!n0[0].held);
        assert_eq!(n0[0].ordinals, [0]);
        assert!(n1[0].held);
        assert_eq!(n1[0].spec.image.as_deref(), Some("web:v1"));
    }

    /// #2700: v2's rollout failed and both nodes stayed on v1. Then n1 lost
    /// its instances (a power-off): its report shows nothing of the app.
    /// The leader hands it v1, held, to start again, never the failed v2.
    #[test]
    fn a_node_that_lost_a_held_apps_share_is_handed_the_held_spec() {
        let start = Instant::now();
        let desired = desired_state(&[AppCase {
            spec: Some(1),
            placements: vec![(0, 0), (1, 1)],
            released: vec![0],
            failed: Some(1),
            steps: Vec::new(),
        }]);
        let on_v1 = ReportCase {
            running: vec![(0, 0)],
            converged: vec![(0, 0)],
            stale: false,
            deadline_secs: 60,
        };
        let lost = ReportCase {
            running: Vec::new(),
            converged: Vec::new(),
            stale: false,
            deadline_secs: 60,
        };
        let (_tx, rx) = watch::channel(aggregated(&[Some(on_v1), Some(lost)], start));
        let mut index = PlacementIndex::new(Some(rx));
        let inputs = PlacementInputs::of(&desired);
        for name in ["n0", "n1"] {
            let assignments = index.node_assignments(&inputs, &NodeId::new(name), start);
            assert!(assignments[0].held, "{name}");
            assert_eq!(
                assignments[0].spec.image.as_deref(),
                Some("web:v1"),
                "{name}"
            );
        }
    }

    #[test]
    fn a_report_that_goes_stale_between_publishes_is_read_as_stale() {
        let start = Instant::now();
        let desired = rolling_cluster();
        // n0 converged on v2 and is healthy until its report ages out.
        let on_v2 = ReportCase {
            running: vec![(0, 0)],
            converged: vec![(0, 1)],
            stale: false,
            deadline_secs: 10,
        };
        let on_v1 = ReportCase {
            running: vec![(0, 0)],
            converged: vec![(0, 0)],
            stale: false,
            deadline_secs: 60,
        };
        let (_tx, rx) = watch::channel(aggregated(&[Some(on_v2), Some(on_v1)], start));
        let mut index = PlacementIndex::new(Some(rx));
        let inputs = PlacementInputs::of(&desired);
        let n0 = NodeId::new("n0");
        assert!(!index.node_assignments(&inputs, &n0, start)[0].held);
        // No new snapshot, but n0's report is stale now: the leader can't
        // tell that it runs v2, and it has no step, so it holds.
        let later = start + Duration::from_secs(11);
        assert!(index.node_assignments(&inputs, &n0, later)[0].held);
    }

    #[test]
    fn steady_state_reads_no_report() {
        // A scale change keeps the released spec: nothing is rolling, so the
        // index builds no holds from the reports.
        let desired = desired_state(&[AppCase {
            spec: Some(0),
            placements: vec![(0, 0), (1, 1)],
            released: vec![0],
            failed: None,
            steps: Vec::new(),
        }]);
        let (_tx, rx) = watch::channel(AggregatedState::default());
        let mut index = PlacementIndex::new(Some(rx));
        let inputs = PlacementInputs::of(&desired);
        let assignments = index.node_assignments(&inputs, &NodeId::new("n1"), Instant::now());
        assert!(!assignments[0].held);
        assert!(index.holds.as_ref().unwrap().held.is_empty());
        assert_eq!(index.holds.as_ref().unwrap().valid_until, None);
    }
}
