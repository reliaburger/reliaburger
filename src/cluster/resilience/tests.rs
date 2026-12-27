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
            abandoned: &|| false,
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
        abandoned: &|| false,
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
/// council's state, the leader's cache and its membership view are exactly
/// what they were, whole.
#[test]
fn asking_for_an_assessment_moves_nothing() {
    let mut cluster = Cluster::new(vec![node("n1", 2000, &[]), node("n2", 1000, &[])]);
    cluster.run("web", spec(900, 2), &["n1", "n2"]);
    cluster
        .cache
        .record_serving_instance(&NodeId::new("n1"), &AppId::new("web", "default"), 0);
    let desired = serde_json::to_string(&cluster.desired).unwrap();
    let cache = cluster.cache.clone();
    let members = format!("{:?}", cluster.members.alive);
    let _ = cluster.assess();
    assert_eq!(serde_json::to_string(&cluster.desired).unwrap(), desired);
    assert_eq!(cluster.cache, cache);
    assert_eq!(format!("{:?}", cluster.members.alive), members);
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

/// The review of #3254: gossip reaps a dead node after a minute while the
/// council can still place a replica there. Such a replica may not run, so
/// "if n1 dies" can't count n2's as serving: web is unknown, and names n2.
/// That says nothing about an app with no replica there (#3258): api still
/// gets a definite answer.
#[test]
fn a_replica_on_a_reaped_node_makes_only_its_app_unknown() {
    let mut cluster = Cluster::new(vec![node("n1", 4000, &[]), node("n3", 4000, &[])]);
    cluster.run("web", with_goals(spec(500, 2), true, None), &["n1", "n2"]);
    cluster.run("api", with_goals(spec(500, 2), true, None), &["n1", "n3"]);
    let assessment = cluster.assess();
    assert_eq!(assessment.unknown, None);

    let web = app(&assessment, "web");
    let unknown = web.unknown.as_deref().expect("unknown, not a guess");
    assert!(
        unknown.contains("n2 holds a replica but sent no fresh report"),
        "{unknown}"
    );
    assert!(web.losses.is_empty(), "{web:#?}");
    assert!(!web.keeps_serving_after_any_node());
    assert_eq!(
        web.goals[0].verdict,
        Verdict::Unknown {
            reason: unknown.to_string()
        }
    );

    let api = app(&assessment, "api");
    assert_eq!(api.unknown, None);
    assert_eq!(api.goals[0].verdict, Verdict::Met);
    assert_eq!(
        on_node(api, "n1").replacement,
        Replacement::Restored {
            onto: vec!["n3".into()]
        }
    );
}

/// Two reaped nodes under one app are named together.
#[test]
fn an_app_on_two_reaped_nodes_names_both() {
    let mut cluster = Cluster::new(vec![node("n1", 4000, &[])]);
    cluster.run("web", spec(500, 3), &["n1", "n2", "n4"]);
    let assessment = cluster.assess();
    let unknown = app(&assessment, "web").unknown.clone().unwrap();
    assert!(
        unknown.contains("n2, n4 hold replicas but sent no fresh report"),
        "{unknown}"
    );
}

/// A replica a move in flight holds stays where the move has it (#657), so
/// losing its node waits on the move, not on a replacement.
#[test]
fn a_replica_a_move_holds_is_held_by_the_move() {
    let mut cluster = three_nodes();
    let web = cluster.run("web", spec(500, 1), &["n1"]);
    cluster.desired.moves.records.insert(
        crate::moves::MoveId(1),
        crate::moves::MoveRecord {
            id: crate::moves::MoveId(1),
            replica: crate::moves::Replica {
                app: web.clone(),
                ordinal: 0,
            },
            source: NodeId::new("n1"),
            target: NodeId::new("n2"),
            mode: crate::moves::MoveMode::Cold,
            epoch: 0,
            spec_fingerprint: String::new(),
            phase: crate::moves::MovePhase::Prepared,
            requested_by: "alice".into(),
            requested_at_unix_ms: 1,
            changed_at_unix_ms: 1,
            reason: None,
            stopped_in: None,
            carries_volumes: false,
            volumes: Vec::new(),
            imported_bytes: 0,
            sized_volumes: false,
            cause: crate::moves::MoveCause::Operator,
        },
    );
    let outcome = on_node(app(&cluster.assess(), "web"), "n1").clone();
    assert_eq!(
        outcome.replacement,
        Replacement::HeldByMove { node: "n1".into() }
    );
}

/// A pass that filled up and left the app to the next one can't say: the
/// replacement is unknown, and says why.
#[test]
fn a_full_pass_leaves_the_replacement_unknown() {
    let cluster = {
        let mut cluster = three_nodes();
        cluster.run("web", spec(500, 2), &["n1", "n2"]);
        cluster
    };
    let council = CouncilMargin::default();
    let web = AppId::new("web", "default");
    let exposure = Exposure {
        app: &web,
        spec: &cluster.desired.apps[&web],
        placements: &cluster.desired.scheduling[&web],
        council: &council,
    };
    let full = PassPlan {
        deferred: 1,
        ..PassPlan::default()
    };
    let lost = BTreeSet::from([NodeId::new("n1")]);
    assert_eq!(
        exposure.replacement(&cluster.desired, &full, &lost),
        Replacement::Unknown {
            reason: "the placement pass was full and left it to the next one".into()
        }
    );
}

/// A definite failure settles a goal whatever another loss can't decide.
#[test]
fn a_definite_failure_outweighs_an_unknown_loss() {
    let outcome = |node: &str, serving, replacement| LossOutcome {
        loss: Loss::Node { node: node.into() },
        serving,
        replacement,
        data: DataOutcome::NotAtRisk,
        council_keeps_quorum: None,
    };
    let placements = [Placement {
        node_id: NodeId::new("n1"),
        resources: Resources::default(),
        ordinal: 0,
    }];
    let losses = [
        outcome(
            "n1",
            Serving::Keeps { replicas: 1 },
            Replacement::Unknown {
                reason: "full".into(),
            },
        ),
        outcome(
            "n2",
            Serving::Keeps { replicas: 1 },
            Replacement::Short {
                missing: 1,
                reason: "no room".into(),
            },
        ),
    ];
    assert!(matches!(
        verdict(&placements, &losses),
        Verdict::NotMet { reasons } if reasons.len() == 1 && reasons[0].starts_with("if n2 dies")
    ));
    assert!(matches!(
        verdict(&placements, &losses[..1]),
        Verdict::Unknown { .. }
    ));
}

/// Two voters need both: losing either takes the majority.
#[test]
fn two_voters_lose_the_majority_without_either() {
    let mut cluster = three_nodes().voters(&["n1", "n2"]);
    cluster.run("web", spec(500, 2), &["n2", "n3"]);
    let assessment = cluster.assess();
    assert_eq!(assessment.council.majority, 2);
    assert_eq!(assessment.council.critical_voters(), ["n1", "n2"]);
    let web = app(&assessment, "web");
    assert_eq!(on_node(web, "n2").replacement, Replacement::NoQuorum);
    assert!(on_node(web, "n3").survives());
}

/// A cordoned node (an operator's, or a drain's) takes no new work, so it
/// can't take a replacement either, as the real pass sees it.
#[test]
fn a_cordoned_or_draining_node_takes_no_replacement() {
    let mut cordoned = node("n2", 4000, &[]);
    cordoned.cordoned = true;
    let mut draining = node("n3", 4000, &[]);
    draining.cordoned = true;
    let mut cluster = Cluster::new(vec![node("n1", 4000, &[]), cordoned, draining]);
    cluster.run("web", spec(500, 1), &["n1"]);
    let outcome = on_node(app(&cluster.assess(), "web"), "n1").clone();
    assert!(
        matches!(outcome.replacement, Replacement::Short { missing: 1, .. }),
        "{outcome:?}"
    );
}

/// A replacement needs a node with the app's required labels.
#[test]
fn a_replacement_needs_a_node_with_the_required_labels() {
    let mut cluster = Cluster::new(vec![
        node("n1", 4000, &[("disk", "ssd")]),
        node("n2", 4000, &[]),
    ]);
    let mut pinned = spec(500, 1);
    pinned.placement = Some(toml::from_str("required = ['disk=ssd']").unwrap());
    cluster.run("db", pinned, &["n1"]);
    let outcome = on_node(app(&cluster.assess(), "db"), "n1").clone();
    let Replacement::Short { missing, reason } = &outcome.replacement else {
        panic!("{outcome:?}");
    };
    assert_eq!(*missing, 1);
    assert!(reason.contains("label"), "{reason}");
}

/// What the app was short of before the loss isn't the loss's doing. web
/// wants three replicas and runs two; a fourth node has joined with room for
/// one since the council recorded it one short. Losing n1 leaves room for
/// one of the two it then needs: still one short, as it was, so the loss
/// itself is restored. Without the recorded shortfall it's one short.
#[test]
fn a_shortfall_from_before_the_loss_isnt_counted_against_it() {
    let mut cluster = Cluster::new(vec![
        node("n1", 1000, &[]),
        node("n2", 1000, &[]),
        node("n4", 1000, &[]),
    ]);
    let web = cluster.run("web", spec(1000, 3), &["n1", "n2"]);
    let fresh = on_node(app(&cluster.assess(), "web"), "n1").clone();
    assert!(
        matches!(fresh.replacement, Replacement::Short { missing: 1, .. }),
        "{fresh:?}"
    );
    cluster.desired.unschedulable.insert(
        web,
        crate::meat::types::Unschedulable {
            placed: 2,
            wanted: 3,
            reason: crate::meat::types::UnplacedReason::NoRoom,
        },
    );
    let already_short = on_node(app(&cluster.assess(), "web"), "n1").clone();
    assert_eq!(
        already_short.replacement,
        Replacement::Restored {
            onto: vec!["n4".into()]
        }
    );
}

/// Losing a zone whose replicas the other zone has no room for is a short
/// domain loss, explained like a node's.
#[test]
fn a_zone_the_other_zone_has_no_room_for_is_short() {
    let mut cluster = Cluster::new(vec![
        node("a1", 4000, &[("zone", "a")]),
        node("a2", 4000, &[("zone", "a")]),
        node("b1", 600, &[("zone", "b")]),
    ]);
    cluster.run(
        "web",
        with_goals(spec(500, 2), false, Some("zone")),
        &["a1", "b1"],
    );
    let web = app(&cluster.assess(), "web").clone();
    let zone_a = web
        .losses
        .iter()
        .find(|outcome| matches!(&outcome.loss, Loss::Domain { value, .. } if value == "a"))
        .unwrap();
    assert_eq!(zone_a.serving, Serving::Keeps { replicas: 1 });
    assert!(
        matches!(zone_a.replacement, Replacement::Short { missing: 1, .. }),
        "{zone_a:?}"
    );
    let Verdict::NotMet { reasons } = &web.goals[0].verdict else {
        panic!("{web:?}");
    };
    assert!(
        reasons[0].starts_with("if zone=a (a1, a2) dies"),
        "{reasons:?}"
    );
}

/// A daemon set's copy can keep a managed volume (the config accepts it);
/// it needs no replacement, but its data on the lost node is gone.
#[test]
fn a_daemon_sets_volume_on_a_lost_node_is_its_only_copy() {
    let config = crate::config::Config::parse(
        "[app.agent]\nimage = 'agent:1'\nreplicas = '*'\n[[app.agent.volumes]]\npath = '/data'\n",
    )
    .unwrap();
    config.validate().unwrap();
    let mut cluster = three_nodes();
    cluster.run("agent", config.app["agent"].clone(), &["n1", "n2", "n3"]);
    let agent = app(&cluster.assess(), "agent").clone();
    assert!(agent.volume);
    let outcome = on_node(&agent, "n1");
    assert_eq!(outcome.replacement, Replacement::NotNeeded);
    assert_eq!(outcome.data, DataOutcome::OnlyCopy { node: "n1".into() });
}

/// An image app's goal says what it takes on trust: the image's copies.
#[test]
fn an_image_apps_goal_carries_the_image_caveat() {
    let mut cluster = three_nodes();
    cluster.run(
        "web",
        with_goals(spec(500, 3), true, None),
        &["n1", "n2", "n3"],
    );
    let web = app(&cluster.assess(), "web").clone();
    let caveat = web.goals[0].caveat.as_deref().unwrap();
    assert!(caveat.contains("x:1"), "{caveat}");
    assert!(caveat.contains("registry-redundancy"), "{caveat}");
}

/// One assessment at a time: a question asked while one runs gets its
/// answer, and the run ends with the last waiter served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn questions_asked_while_an_assessment_runs_share_its_answer() {
    let in_flight = InFlight::default();
    let (first, first_answer) = tokio::sync::oneshot::channel();
    let (second, second_answer) = tokio::sync::oneshot::channel();
    assert!(
        in_flight.join(first).await,
        "the first question starts a run"
    );
    assert!(!in_flight.join(second).await, "the second waits for it");
    let run = in_flight.clone();
    tokio::task::spawn_blocking(move || {
        run.finish(Assessment {
            unknown: Some("shared".into()),
            ..Assessment::default()
        })
    })
    .await
    .unwrap();
    assert_eq!(
        first_answer.await.unwrap().unknown.as_deref(),
        Some("shared")
    );
    assert_eq!(
        second_answer.await.unwrap().unknown.as_deref(),
        Some("shared")
    );
    let (third, _answer) = tokio::sync::oneshot::channel();
    assert!(
        in_flight.join(third).await,
        "a finished run lets the next start"
    );
}

/// The loop's answer runs the assessment off the runtime and hands it
/// over; one nobody waits for any more stops before its next app.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_assessment_nobody_waits_for_stops_early() {
    let mut cluster = three_nodes();
    cluster.run("web", spec(500, 3), &["n1", "n2", "n3"]);
    let in_flight = InFlight::default();
    let (waiter, answer) = tokio::sync::oneshot::channel();
    answer_and_wait(
        &in_flight,
        waiter,
        Inputs {
            cache: cluster.cache.clone(),
            desired: cluster.desired.clone(),
            members: cluster.members.clone(),
            dns_required: false,
            voters: BTreeSet::new(),
            stale: Vec::new(),
        },
    )
    .await;
    assert_eq!(answer.await.unwrap().apps.len(), 1);

    let (waiter, answer) = tokio::sync::oneshot::channel();
    assert!(in_flight.join(waiter).await);
    drop(answer);
    let run = in_flight.clone();
    assert!(
        tokio::task::spawn_blocking(move || run.abandoned())
            .await
            .unwrap(),
        "every waiter gone is abandoned"
    );

    let stopped = assess(&ClusterView {
        cache: &cluster.cache,
        desired: &cluster.desired,
        members: &cluster.members,
        dns_required: false,
        voters: &cluster.voters,
        stale: Vec::new(),
        abandoned: &|| true,
    });
    assert!(stopped.apps.is_empty());
    assert_eq!(
        stopped.unknown.as_deref(),
        Some("nobody is waiting for this assessment any more")
    );
}

async fn answer_and_wait(
    in_flight: &InFlight,
    waiter: tokio::sync::oneshot::Sender<Assessment>,
    inputs: Inputs,
) {
    answer(in_flight, waiter, inputs)
        .await
        .expect("nothing else runs, so this starts one")
        .await
        .unwrap();
}

/// What the assessment costs at a realistic size: 50 nodes and 500 apps of
/// three replicas, every node holding some. The number goes in the PR; the
/// bound only catches a blow-up.
#[test]
fn an_assessment_of_fifty_nodes_and_five_hundred_apps_is_bounded() {
    let mut cluster = Cluster::new(
        (0..50)
            .map(|index| node(&format!("n{index}"), 64_000, &[]))
            .collect(),
    );
    for index in 0..500 {
        let nodes: Vec<String> = (0..3)
            .map(|r| format!("n{}", (index + r * 17) % 50))
            .collect();
        let nodes: Vec<&str> = nodes.iter().map(String::as_str).collect();
        cluster.run(&format!("app{index}"), spec(100, 3), &nodes);
    }
    let started = std::time::Instant::now();
    let assessment = cluster.assess();
    let took = started.elapsed();
    eprintln!("assessment of 50 nodes x 500 apps took {took:?}");
    assert_eq!(assessment.apps.len(), 500);
    assert!(assessment.apps.iter().all(|app| app.losses.len() == 3));
    assert!(took < std::time::Duration::from_secs(60), "{took:?}");
}

// --- The property against the scheduler ---

/// One generated cluster: each node's CPU and zone, and each app's request
/// and replica count.
#[derive(Debug, Clone)]
struct Generated {
    nodes: Vec<(u64, bool)>,
    apps: Vec<(u64, u32)>,
    /// Whether one more app has its replica on a node gossip has reaped.
    stranded: bool,
}

fn generated() -> impl Strategy<Value = Generated> {
    (
        prop::collection::vec((1u64..=8, any::<bool>()), 2..=5),
        prop::collection::vec((1u64..=8, 1u32..=3), 1..=4),
        any::<bool>(),
    )
        .prop_map(|(nodes, apps, stranded)| Generated {
            nodes: nodes
                .into_iter()
                .map(|(cpu, zone_a)| (cpu * 500, zone_a))
                .collect(),
            apps: apps
                .into_iter()
                .map(|(cpu, replicas)| (cpu * 250, replicas))
                .collect(),
            stranded,
        })
}

fn node_name(index: usize) -> String {
    format!("n{index}")
}

/// The scheduler's cache for `generated`, leaving out `lost`: built from
/// scratch, not by the assessment's own removal.
fn cache_without(
    generated: &Generated,
    lost: &BTreeSet<String>,
) -> (ClusterStateCache, HashSet<NodeId>) {
    let mut cache = ClusterStateCache::new();
    let mut alive = HashSet::new();
    for (index, (cpu, zone_a)) in generated.nodes.iter().enumerate() {
        let name = node_name(index);
        if lost.contains(&name) {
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
    let (mut cache, alive) = cache_without(generated, &BTreeSet::new());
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
    if generated.stranded {
        let stranded = AppId::new(STRANDED_APP, "default");
        desired.apps.insert(
            stranded.clone(),
            with_goals(spec(250, 1), true, Some("zone")),
        );
        desired.scheduling.insert(
            stranded,
            vec![Placement {
                node_id: NodeId::new(REAPED_NODE),
                resources: Resources::new(250, 0, 0),
                ordinal: 0,
            }],
        );
    }
    desired
}

/// The generated app placed on a node the scheduler's cache doesn't hold.
const STRANDED_APP: &str = "stranded";
/// The node gossip has reaped.
const REAPED_NODE: &str = "reaped";

/// How many of the app's replicas a pass without `lost` places off the
/// lost nodes.
fn placed_without(
    generated: &Generated,
    desired: &DesiredState,
    lost: &BTreeSet<String>,
    app: &AppId,
) -> usize {
    let (mut cache, alive) = cache_without(generated, lost);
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
    plan.decisions
        .into_iter()
        .find(|decision| &decision.app_id == app)
        .map(|decision| decision.placements)
        .unwrap_or_else(|| desired.scheduling.get(app).cloned().unwrap_or_default())
        .iter()
        .filter(|p| !lost.contains(&p.node_id.0))
        .count()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The assessment agrees with the scheduler, for every node it says an
    /// app runs on and every zone it spreads over. Where it says the app is
    /// restored, a placement pass rebuilt without those nodes places at
    /// least as many of its replicas off them as it ran before; where it
    /// says short, fewer. It keeps serving exactly when replicas are left
    /// off the lost nodes. Where it says a goal holds, every loss the goal
    /// covers is restored. An app stranded on a reaped node is unknown,
    /// naming it, and changes none of that for the rest (#3258).
    #[test]
    fn the_assessment_agrees_with_a_placement_pass_without_the_node(generated in generated()) {
        let desired = placed(&generated);
        let (cache, alive) = cache_without(&generated, &BTreeSet::new());
        let members = PassMembers { alive, ..PassMembers::default() };
        let voters = BTreeSet::new();
        let assessment = assess(&ClusterView {
            cache: &cache,
            desired: &desired,
            members: &members,
            dns_required: false,
            voters: &voters,
            stale: Vec::new(),
            abandoned: &|| false,
        });
        prop_assert_eq!(assessment.unknown, None);
        prop_assert_eq!(
            assessment.apps.len(),
            generated.apps.len() + usize::from(generated.stranded)
        );
        for assessed in &assessment.apps {
            if assessed.app.name == STRANDED_APP {
                let reason = assessed.unknown.as_deref().unwrap_or_default();
                prop_assert!(reason.contains(REAPED_NODE), "{:?}", assessed);
                prop_assert!(assessed.losses.is_empty(), "{:?}", assessed);
                prop_assert!(
                    assessed.goals.iter().all(|goal| matches!(goal.verdict, Verdict::Unknown { .. })),
                    "{:?}", assessed
                );
                continue;
            }
            prop_assert_eq!(&assessed.unknown, &None);
            let before = desired.scheduling.get(&assessed.app).cloned().unwrap_or_default();
            for outcome in &assessed.losses {
                let lost: BTreeSet<String> = match &outcome.loss {
                    Loss::Node { node } => BTreeSet::from([node.clone()]),
                    Loss::Domain { nodes, .. } => nodes.iter().cloned().collect(),
                };
                let after = placed_without(&generated, &desired, &lost, &assessed.app);
                let left = before.iter().filter(|p| !lost.contains(&p.node_id.0)).count();
                prop_assert_eq!(
                    outcome.serving == Serving::Stops,
                    left == 0,
                    "serving: {:?}", outcome
                );
                match &outcome.replacement {
                    Replacement::Restored { .. } => prop_assert!(
                        after >= before.len(),
                        "{:?} said restored, the pass placed {} of {}", outcome, after, before.len()
                    ),
                    Replacement::Short { .. } => prop_assert!(
                        after < before.len(),
                        "{:?} said short, the pass placed {} of {}", outcome, after, before.len()
                    ),
                    other => prop_assert!(false, "unexpected {:?}", other),
                }
            }
            for goal in &assessed.goals {
                if goal.verdict != Verdict::Met {
                    continue;
                }
                for outcome in &assessed.losses {
                    let covered = matches!(
                        (&goal.goal, &outcome.loss),
                        (Goal::SurviveNodeLoss, Loss::Node { .. })
                            | (Goal::SpreadAcross { .. }, Loss::Domain { .. })
                    );
                    if covered {
                        prop_assert!(outcome.survives(), "{:?} met, but {:?}", goal, outcome);
                    }
                }
            }
            let node_losses = assessed
                .losses
                .iter()
                .filter(|outcome| matches!(outcome.loss, Loss::Node { .. }))
                .count();
            prop_assert_eq!(node_losses, assessed.nodes.len(), "one loss per node it runs on");
        }
    }
}

/// Removing a node leaves the cache exactly as if the node had never
/// reported: every map, compared whole against a cache built without it.
#[test]
fn removing_a_node_forgets_what_it_reported() {
    let web = AppId::new("web", "default");
    let host = AppId::new("host", "default");
    let report = |cache: &mut ClusterStateCache, name: &str| {
        let id = NodeId::new(name);
        cache.set_node(node(name, 1000, &[]));
        cache.record_serving_instance(&id, &web, 0);
        cache.record_reported_instance(&id, &web, 0, Resources::new(100, 0, 0));
        cache.reserve_committed_instance(&id, &web, 0, Resources::new(100, 0, 0));
        cache.record_capacity_refusal(&id, &web, &[1]);
        cache.record_job_reservations(&id, Resources::new(50, 0, 0));
        cache.record_reported_port(&id, &host, 8080);
    };
    let mut cache = ClusterStateCache::new();
    cache.record_host_port(&host, Some(8080));
    cache.set_preferred_targets(HashSet::from([NodeId::new("n1"), NodeId::new("n2")]));
    report(&mut cache, "n1");
    report(&mut cache, "n2");
    cache.remove_node(&NodeId::new("n1"));

    let mut without = ClusterStateCache::new();
    without.record_host_port(&host, Some(8080));
    without.set_preferred_targets(HashSet::from([NodeId::new("n2")]));
    report(&mut without, "n2");
    assert_eq!(cache, without);
}
