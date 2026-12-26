//! The assessment's scenarios, as #631 lists them, and its property against
//! the scheduler: what it says the survivors do is what a placement pass
//! without the lost node does.

use std::collections::{BTreeSet, HashSet};

use proptest::prelude::*;

use super::*;
use crate::meat::cluster_state::SchedulerNodeState;
use crate::meat::quota::QuotaLedger;
use crate::meat::types::Resources;

const GIB: u64 = 1024 * 1024 * 1024;

fn node(name: &str, cpu: u64, labels: &[(&str, &str)]) -> SchedulerNodeState {
    SchedulerNodeState {
        node_id: NodeId::new(name),
        allocatable: Resources::new(cpu, 8 * GIB, 0),
        allocated: Resources::default(),
        labels: labels
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        ready: true,
        cordoned: false,
        capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
        app_replicas: Default::default(),
        uptime_secs: 86400,
        cached_images: Default::default(),
    }
}

fn spec(cpu: u64, replicas: u32) -> AppSpec {
    let mut spec: AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
    spec.replicas = Replicas::Fixed(replicas);
    spec.cpu = Some(crate::config::types::ResourceRange {
        request: cpu,
        limit: cpu,
    });
    spec
}

fn with_goals(mut spec: AppSpec, survive: bool, spread: Option<&str>) -> AppSpec {
    let placement = spec.placement.get_or_insert_with(Default::default);
    placement.survive_node_loss = survive;
    placement.spread_across = spread.map(str::to_string);
    spec
}

/// A cluster, its council's state and its voters, as the leader sees them.
struct Cluster {
    cache: ClusterStateCache,
    desired: DesiredState,
    members: PassMembers,
    voters: BTreeSet<String>,
}

impl Cluster {
    fn new(nodes: Vec<SchedulerNodeState>) -> Self {
        let mut cache = ClusterStateCache::new();
        let mut alive = HashSet::new();
        for state in nodes {
            alive.insert(state.node_id.clone());
            cache.set_node(state);
        }
        Self {
            cache,
            desired: DesiredState::default(),
            members: PassMembers {
                alive,
                ..PassMembers::default()
            },
            voters: BTreeSet::new(),
        }
    }

    /// Run `app` as `spec`, its replicas where `placed` says.
    fn run(&mut self, app: &str, spec: AppSpec, placed: &[&str]) -> AppId {
        let id = AppId::new(app, "default");
        let resources = Resources::new(spec.cpu.as_ref().map_or(0, |cpu| cpu.request), 0, 0);
        let placements = placed
            .iter()
            .zip(0u32..)
            .map(|(node, ordinal)| Placement {
                node_id: NodeId::new(*node),
                resources,
                ordinal,
            })
            .collect();
        self.desired.apps.insert(id.clone(), spec);
        self.desired.scheduling.insert(id.clone(), placements);
        id
    }

    fn voters(mut self, voters: &[&str]) -> Self {
        self.voters = voters.iter().map(|voter| voter.to_string()).collect();
        self
    }

    fn assess(&self) -> Assessment {
        assess(&ClusterView {
            cache: &self.cache,
            desired: &self.desired,
            members: &self.members,
            dns_required: false,
            voters: &self.voters,
            stale: Vec::new(),
        })
    }
}

fn app<'a>(assessment: &'a Assessment, name: &str) -> &'a AppAssessment {
    assessment
        .apps
        .iter()
        .find(|app| app.app.name == name)
        .unwrap_or_else(|| panic!("{name} not assessed: {assessment:#?}"))
}

fn on_node<'a>(app: &'a AppAssessment, node: &str) -> &'a LossOutcome {
    app.losses
        .iter()
        .find(|outcome| outcome.loss == Loss::Node { node: node.into() })
        .unwrap_or_else(|| panic!("no loss of {node}: {app:#?}"))
}

fn three_nodes() -> Cluster {
    Cluster::new(vec![
        node("n1", 4000, &[]),
        node("n2", 4000, &[]),
        node("n3", 4000, &[]),
    ])
}

#[test]
fn replicas_on_three_nodes_keep_serving_and_come_back_whichever_node_dies() {
    let mut cluster = three_nodes();
    cluster.run(
        "web",
        with_goals(spec(500, 3), true, None),
        &["n1", "n2", "n3"],
    );
    let assessment = cluster.assess();
    assert_eq!(assessment.unknown, None);
    let web = app(&assessment, "web");
    assert_eq!(web.placed, 3);
    assert_eq!(web.losses.len(), 3);
    for lost in ["n1", "n2", "n3"] {
        let outcome = on_node(web, lost);
        assert_eq!(outcome.serving, Serving::Keeps { replicas: 2 });
        let Replacement::Restored { onto } = &outcome.replacement else {
            panic!("{outcome:?}");
        };
        assert_eq!(onto.len(), 1);
        assert_ne!(onto[0], lost);
        assert_eq!(outcome.data, DataOutcome::NotAtRisk);
    }
    assert!(web.keeps_serving_after_any_node());
    assert_eq!(web.goals[0].goal, Goal::SurviveNodeLoss);
    assert_eq!(web.goals[0].verdict, Verdict::Met);
}

#[test]
fn one_replica_stops_serving_when_its_node_dies() {
    let mut cluster = three_nodes();
    cluster.run("web", with_goals(spec(500, 1), true, None), &["n2"]);
    let web = app(&cluster.assess(), "web").clone();
    let outcome = on_node(&web, "n2");
    assert_eq!(outcome.serving, Serving::Stops);
    // A stateless replica still comes back elsewhere.
    assert!(matches!(outcome.replacement, Replacement::Restored { .. }));
    assert!(!web.keeps_serving_after_any_node());
    let Verdict::NotMet { reasons } = &web.goals[0].verdict else {
        panic!("{web:?}");
    };
    assert_eq!(reasons.len(), 1);
    assert!(
        reasons[0].starts_with("if n2 dies: it stops serving"),
        "{reasons:?}"
    );
}

/// #631's second acceptance criterion: an app can keep serving but fail the
/// replacement check. Two 1500m replicas on the large node and a medium one,
/// with only small nodes left beside them: losing the large node leaves one
/// serving, and no survivor has room for its replacement.
#[test]
fn an_app_can_keep_serving_but_fail_the_replacement_check_when_the_largest_node_dies() {
    let mut cluster = Cluster::new(vec![
        node("large", 8000, &[]),
        node("medium", 2000, &[]),
        node("small-1", 1000, &[]),
        node("small-2", 1000, &[]),
    ]);
    cluster.run(
        "batch",
        with_goals(spec(1500, 2), true, None),
        &["large", "medium"],
    );
    let batch = app(&cluster.assess(), "batch").clone();
    let outcome = on_node(&batch, "large");
    assert_eq!(outcome.serving, Serving::Keeps { replicas: 1 });
    let Replacement::Short { missing, reason } = &outcome.replacement else {
        panic!("{outcome:?}");
    };
    assert_eq!(*missing, 1);
    assert!(reason.contains("room"), "{reason}");
    let sentence = outcome.describe();
    assert!(
        sentence.contains("it keeps serving on 1 replica"),
        "{sentence}"
    );
    assert!(
        sentence.contains("but no node can take 1 replacement"),
        "{sentence}"
    );

    // Losing the medium node is fine: the large one has room.
    assert!(on_node(&batch, "medium").survives());
    let Verdict::NotMet { reasons } = &batch.goals[0].verdict else {
        panic!("{batch:?}");
    };
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(reasons[0].starts_with("if large dies"), "{reasons:?}");
}

/// Heterogeneous nodes: the replacement goes where the scheduler would put
/// it, the node with room, never the full one.
#[test]
fn a_replacement_goes_to_the_survivor_with_room() {
    let mut cluster = Cluster::new(vec![
        node("n1", 4000, &[]),
        node("full", 1000, &[]),
        node("roomy", 8000, &[]),
    ]);
    cluster.run("filler", spec(1000, 1), &["full"]);
    let web = cluster.run("web", spec(800, 2), &["n1", "roomy"]);
    let assessment = cluster.assess();
    let outcome = on_node(app(&assessment, "web"), "n1");
    assert_eq!(
        outcome.replacement,
        Replacement::Restored {
            onto: vec!["roomy".into()]
        }
    );
    assert_eq!(web.name, "web");
}

/// A namespace quota that already holds an app below its count keeps the
/// replacement out too: the pass admits nothing for it.
#[test]
fn a_quota_that_blocks_the_app_blocks_its_replacement() {
    let mut cluster = three_nodes();
    cluster.desired.namespaces.insert(
        "default".into(),
        crate::config::NamespaceSpec {
            cpu: Some("2000m".into()),
            memory: None,
            gpu: None,
            max_apps: None,
            max_replicas: None,
            secret_key: false,
        },
    );
    cluster.run("web", with_goals(spec(1000, 3), true, None), &["n1", "n2"]);
    let web = app(&cluster.assess(), "web").clone();
    let outcome = on_node(&web, "n1");
    assert_eq!(outcome.serving, Serving::Keeps { replicas: 1 });
    assert!(
        matches!(outcome.replacement, Replacement::QuotaBlocked { .. }),
        "{outcome:?}"
    );
    assert!(matches!(web.goals[0].verdict, Verdict::NotMet { .. }));
}

/// #631's first acceptance criterion: replicas that share a zone can't meet
/// a zone goal, whatever their node count.
#[test]
fn same_zone_replicas_fail_a_zone_goal() {
    let mut cluster = Cluster::new(vec![
        node("a1", 4000, &[("zone", "a")]),
        node("a2", 4000, &[("zone", "a")]),
        node("b1", 4000, &[("zone", "b")]),
    ]);
    cluster.run(
        "web",
        with_goals(spec(500, 2), true, Some("zone")),
        &["a1", "a2"],
    );
    let web = app(&cluster.assess(), "web").clone();
    // It survives any one node...
    assert_eq!(web.goals[0].verdict, Verdict::Met);
    // ...but not its zone.
    assert_eq!(
        web.goals[1].goal,
        Goal::SpreadAcross {
            label: "zone".into()
        }
    );
    assert_eq!(
        web.goals[1].verdict,
        Verdict::NotMet {
            reasons: vec!["every replica is in zone=a".into()]
        }
    );
}

#[test]
fn replicas_in_two_zones_survive_losing_either_zone() {
    let mut cluster = Cluster::new(vec![
        node("a1", 4000, &[("zone", "a")]),
        node("a2", 4000, &[("zone", "a")]),
        node("b1", 4000, &[("zone", "b")]),
    ]);
    cluster.run(
        "web",
        with_goals(spec(500, 2), false, Some("zone")),
        &["a1", "b1"],
    );
    let web = app(&cluster.assess(), "web").clone();
    assert_eq!(web.goals.len(), 1);
    assert_eq!(web.goals[0].verdict, Verdict::Met);
    let zone_a = web
        .losses
        .iter()
        .find(|outcome| matches!(&outcome.loss, Loss::Domain { value, .. } if value == "a"))
        .unwrap();
    assert_eq!(
        zone_a.loss,
        Loss::Domain {
            label: "zone".into(),
            value: "a".into(),
            nodes: vec!["a1".into(), "a2".into()],
        }
    );
    assert_eq!(zone_a.serving, Serving::Keeps { replicas: 1 });
    assert_eq!(
        zone_a.replacement,
        Replacement::Restored {
            onto: vec!["b1".into()]
        }
    );
    assert!(zone_a.describe().starts_with("if zone=a (a1, a2) dies"));
}

/// A node without the label gives "unknown", never a zone of its own.
#[test]
fn a_node_without_the_label_makes_a_zone_goal_unknown() {
    let mut cluster = Cluster::new(vec![
        node("a1", 4000, &[("zone", "a")]),
        node("bare", 4000, &[]),
    ]);
    cluster.run(
        "web",
        with_goals(spec(500, 2), false, Some("zone")),
        &["a1", "bare"],
    );
    let web = app(&cluster.assess(), "web").clone();
    let Verdict::Unknown { reason } = &web.goals[0].verdict else {
        panic!("{web:?}");
    };
    assert!(reason.contains("bare has no `zone` label"), "{reason}");
}

/// #631's third criterion: losing a volume app's node is reported as data
/// loss, apart from placement. Its replica there waits for the node, as the
/// scheduler makes it today.
#[test]
fn a_volume_apps_replica_waits_for_its_node_and_its_data_is_only_there() {
    let mut cluster = three_nodes();
    let mut db: AppSpec = toml::from_str(
        "image = \"postgres:17\"\n[[volumes]]\npath = \"/var/lib/postgresql/data\"\n",
    )
    .unwrap();
    db = with_goals(db, true, None);
    cluster.run("db", db, &["n1"]);
    let db = app(&cluster.assess(), "db").clone();
    assert!(db.volume);
    let outcome = on_node(&db, "n1");
    assert_eq!(outcome.serving, Serving::Stops);
    assert_eq!(
        outcome.replacement,
        Replacement::WaitsForVolume { node: "n1".into() }
    );
    assert_eq!(outcome.data, DataOutcome::OnlyCopy { node: "n1".into() });
    assert!(outcome.describe().contains("waits for n1 to come back"));
}

/// #631's third criterion, the council half: quorum is reported apart, and
/// with no majority nothing can be rescheduled.
#[test]
fn a_lone_voter_is_the_councils_single_point_of_failure() {
    let mut cluster = three_nodes().voters(&["n1"]);
    cluster.run("web", with_goals(spec(500, 2), true, None), &["n1", "n2"]);
    let assessment = cluster.assess();
    assert_eq!(assessment.council.majority, 1);
    assert_eq!(assessment.council.critical_voters(), ["n1"]);
    let web = app(&assessment, "web");
    let lost_voter = on_node(web, "n1");
    assert_eq!(lost_voter.serving, Serving::Keeps { replicas: 1 });
    assert_eq!(lost_voter.council_keeps_quorum, Some(false));
    assert_eq!(lost_voter.replacement, Replacement::NoQuorum);
    let lost_worker = on_node(web, "n2");
    assert_eq!(lost_worker.council_keeps_quorum, Some(true));
    assert!(lost_worker.survives());
    assert!(matches!(web.goals[0].verdict, Verdict::NotMet { .. }));
}

#[test]
fn three_voters_keep_a_majority_without_any_one() {
    let cluster = three_nodes().voters(&["n1", "n2", "n3"]);
    let assessment = cluster.assess();
    assert_eq!(assessment.council.majority, 2);
    assert!(assessment.council.critical_voters().is_empty());
}

#[test]
fn a_daemon_set_needs_no_replacement() {
    let mut cluster = three_nodes();
    let mut daemon = spec(100, 1);
    daemon.replicas = Replicas::DaemonSet;
    cluster.run("agent", with_goals(daemon, true, None), &["n1", "n2", "n3"]);
    let agent = app(&cluster.assess(), "agent").clone();
    assert!(agent.daemon);
    assert_eq!(on_node(&agent, "n1").replacement, Replacement::NotNeeded);
    assert_eq!(agent.goals[0].verdict, Verdict::Met);
}

/// #631's fourth criterion: stale evidence gives "unknown", never a guess.
#[test]
fn stale_evidence_makes_the_whole_assessment_unknown() {
    let mut cluster = three_nodes();
    cluster.run("web", spec(500, 3), &["n1", "n2", "n3"]);
    let assessment = assess(&ClusterView {
        cache: &cluster.cache,
        desired: &cluster.desired,
        members: &cluster.members,
        dns_required: false,
        voters: &cluster.voters,
        stale: vec!["n3 is suspect".into()],
    });
    let unknown = assessment.unknown.unwrap();
    assert!(unknown.contains("n3 is suspect"), "{unknown}");
    assert!(assessment.apps.is_empty());
}

#[test]
fn a_stopped_app_isnt_assessed_and_an_unplaced_one_meets_no_goal() {
    let mut cluster = three_nodes();
    let stopped = cluster.run("stopped", spec(500, 1), &["n1"]);
    cluster.desired.stopped_apps.insert(stopped);
    cluster.run("pending", with_goals(spec(500, 1), true, None), &[]);
    let assessment = cluster.assess();
    assert!(assessment.apps.iter().all(|app| app.app.name != "stopped"));
    let pending = app(&assessment, "pending");
    assert!(pending.losses.is_empty());
    assert!(!pending.keeps_serving_after_any_node());
    assert!(matches!(pending.goals[0].verdict, Verdict::NotMet { .. }));
}

/// #631's fifth criterion: asking for an assessment moves nothing. The
/// council's state and the leader's cache are the same afterwards.
#[test]
fn asking_for_an_assessment_moves_nothing() {
    let mut cluster = Cluster::new(vec![node("n1", 2000, &[]), node("n2", 1000, &[])]);
    cluster.run("web", spec(900, 2), &["n1", "n2"]);
    let before = serde_json::to_string(&cluster.desired).unwrap();
    let allocated_before: Vec<_> = ["n1", "n2"]
        .iter()
        .map(|n| cluster.cache.get_node(&NodeId::new(*n)).unwrap().allocated)
        .collect();
    let _ = cluster.assess();
    assert_eq!(serde_json::to_string(&cluster.desired).unwrap(), before);
    let allocated_after: Vec<_> = ["n1", "n2"]
        .iter()
        .map(|n| cluster.cache.get_node(&NodeId::new(*n)).unwrap().allocated)
        .collect();
    assert_eq!(allocated_before, allocated_after);
}

#[test]
fn an_assessment_reads_back_from_json() {
    let mut cluster = three_nodes().voters(&["n1"]);
    cluster.run(
        "web",
        with_goals(spec(500, 2), true, Some("zone")),
        &["n1", "n2"],
    );
    let assessment = cluster.assess();
    let json = serde_json::to_string(&assessment).unwrap();
    let back: Assessment = serde_json::from_str(&json).unwrap();
    assert_eq!(back, assessment);
}

// --- The property against the scheduler ---

/// One generated cluster: each node's CPU and zone, and each app's request
/// and replica count.
#[derive(Debug, Clone)]
struct Generated {
    nodes: Vec<(u64, bool)>,
    apps: Vec<(u64, u32)>,
}

fn generated() -> impl Strategy<Value = Generated> {
    (
        prop::collection::vec((1u64..=8, any::<bool>()), 2..=5),
        prop::collection::vec((1u64..=8, 1u32..=3), 1..=4),
    )
        .prop_map(|(nodes, apps)| Generated {
            nodes: nodes
                .into_iter()
                .map(|(cpu, zone_a)| (cpu * 500, zone_a))
                .collect(),
            apps: apps
                .into_iter()
                .map(|(cpu, replicas)| (cpu * 250, replicas))
                .collect(),
        })
}

fn node_name(index: usize) -> String {
    format!("n{index}")
}

/// The scheduler's cache for `generated`, leaving out `lost`: built from
/// scratch, not by the assessment's own removal.
fn cache_without(
    generated: &Generated,
    lost: Option<&str>,
) -> (ClusterStateCache, HashSet<NodeId>) {
    let mut cache = ClusterStateCache::new();
    let mut alive = HashSet::new();
    for (index, (cpu, zone_a)) in generated.nodes.iter().enumerate() {
        let name = node_name(index);
        if Some(name.as_str()) == lost {
            continue;
        }
        let zone = if *zone_a { "a" } else { "b" };
        cache.set_node(node(&name, *cpu, &[("zone", zone)]));
        alive.insert(NodeId::new(name));
    }
    (cache, alive)
}

/// What the cluster runs once the leader has placed every generated app
/// from empty, as its first pass would.
fn placed(generated: &Generated) -> DesiredState {
    let mut desired = DesiredState::default();
    for (index, (cpu, replicas)) in generated.apps.iter().enumerate() {
        desired.apps.insert(
            AppId::new(format!("app{index}"), "default"),
            with_goals(spec(*cpu, *replicas), true, Some("zone")),
        );
    }
    let (mut cache, alive) = cache_without(generated, None);
    let members = PassMembers {
        alive,
        ..PassMembers::default()
    };
    let plan = plan_pass(
        &mut cache,
        &desired,
        &members,
        &mut QuotaLedger::default(),
        false,
    );
    for decision in plan.decisions {
        desired
            .scheduling
            .insert(decision.app_id, decision.placements);
    }
    desired.unschedulable = plan.unschedulable.into_iter().collect();
    desired
}

/// The app's placements after a pass without `lost`, and whether the pass
/// left it short.
fn pass_without(
    generated: &Generated,
    desired: &DesiredState,
    lost: &str,
    app: &AppId,
) -> (Vec<Placement>, bool) {
    let (mut cache, alive) = cache_without(generated, Some(lost));
    let members = PassMembers {
        alive,
        ..PassMembers::default()
    };
    let plan = plan_pass(
        &mut cache,
        desired,
        &members,
        &mut QuotaLedger::default(),
        false,
    );
    let short = plan.unschedulable.contains_key(app);
    let placements = plan
        .decisions
        .into_iter()
        .find(|decision| &decision.app_id == app)
        .map(|decision| decision.placements)
        .unwrap_or_else(|| desired.scheduling.get(app).cloned().unwrap_or_default());
    (placements, short)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The assessment agrees with the scheduler. Where it says an app is
    /// restored after losing a node, a placement pass with that node gone
    /// places every replica the app wants, none on the lost node; where it
    /// says the app is short, the pass leaves it short. Where it says a
    /// goal to survive any one node holds, that's true of every node the
    /// app runs on.
    #[test]
    fn the_assessment_agrees_with_a_placement_pass_without_the_node(generated in generated()) {
        let desired = placed(&generated);
        let (cache, alive) = cache_without(&generated, None);
        let members = PassMembers { alive, ..PassMembers::default() };
        let voters = BTreeSet::new();
        let assessment = assess(&ClusterView {
            cache: &cache,
            desired: &desired,
            members: &members,
            dns_required: false,
            voters: &voters,
            stale: Vec::new(),
        });
        prop_assert_eq!(assessment.apps.len(), generated.apps.len());
        for assessed in &assessment.apps {
            let wanted = match desired.apps[&assessed.app].replicas {
                Replicas::Fixed(count) => count as usize,
                Replicas::DaemonSet => unreachable!(),
            };
            let before = desired.scheduling.get(&assessed.app).cloned().unwrap_or_default();
            for outcome in &assessed.losses {
                let Loss::Node { node: lost } = &outcome.loss else { continue };
                let (after, short) = pass_without(&generated, &desired, lost, &assessed.app);
                let left = before.iter().filter(|p| &p.node_id.0 != lost).count();
                prop_assert_eq!(
                    outcome.serving == Serving::Stops,
                    left == 0,
                    "serving: {:?}", outcome
                );
                match &outcome.replacement {
                    Replacement::Restored { onto } => {
                        prop_assert!(!short, "{:?} said restored, the pass is short", outcome);
                        prop_assert_eq!(after.len(), wanted);
                        prop_assert!(after.iter().all(|p| &p.node_id.0 != lost));
                        for node in onto {
                            prop_assert!(after.iter().any(|p| &p.node_id.0 == node));
                        }
                    }
                    Replacement::Short { .. } => {
                        prop_assert!(short, "{:?} said short, the pass placed it", outcome);
                    }
                    other => prop_assert!(false, "unexpected {:?}", other),
                }
            }
            let survive = &assessed.goals[0];
            prop_assert_eq!(&survive.goal, &Goal::SurviveNodeLoss);
            if survive.verdict == Verdict::Met {
                for node in &assessed.nodes {
                    let (after, short) = pass_without(&generated, &desired, node, &assessed.app);
                    prop_assert!(!short);
                    prop_assert_eq!(after.len(), wanted);
                    prop_assert!(after.iter().all(|p| &p.node_id.0 != node));
                    prop_assert!(before.iter().any(|p| &p.node_id.0 != node));
                }
            }
        }
    }
}

#[test]
fn removing_a_node_forgets_what_it_reported() {
    let mut cache = ClusterStateCache::new();
    cache.set_node(node("n1", 1000, &[]));
    cache.set_node(node("n2", 1000, &[]));
    let web = AppId::new("web", "default");
    cache.record_serving_instance(&NodeId::new("n1"), &web, 0);
    cache.remove_node(&NodeId::new("n1"));
    assert!(cache.get_node(&NodeId::new("n1")).is_none());
    assert!(!cache.is_serving(&NodeId::new("n1"), &web, 0));
    assert_eq!(cache.node_count(), 1);
}
