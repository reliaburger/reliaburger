/// Integration tests for agent cluster wiring.
///
/// Verifies that the agent correctly reads cluster data from gossip
/// and Raft subsystems, and responds to snapshot requests from the
/// reporting worker.
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use reliaburger::bun::agent::{AgentCommand, BunAgent, ClusterHandle};
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use reliaburger::council::node::CouncilNode;
use reliaburger::council::state_machine::CouncilStateMachine;
use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};
use reliaburger::grill::ProcessGrill;
use reliaburger::grill::port::PortAllocator;
use reliaburger::meat::NodeId;
use reliaburger::mustard::membership::MembershipSnapshot;
use reliaburger::mustard::state::NodeState;
use reliaburger::mustard::transport::{InMemoryNetwork, MustardTransport, UdpMustardTransport};
use reliaburger::mustard::{GossipConfig, MustardNode};
use reliaburger::reporting::transport::ReportingTransport;
use reliaburger::reporting::worker::CollectSnapshotRequest;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn fast_council_config() -> CouncilConfig {
    CouncilConfig {
        heartbeat_interval_ms: 50,
        election_timeout_min_ms: 200,
        election_timeout_max_ms: 400,
        snapshot_threshold: 100,
        max_in_snapshot_log_to_keep: 50,
    }
}

fn node_info(id: u64, port: u16) -> CouncilNodeInfo {
    CouncilNodeInfo::new(
        format!("127.0.0.1:{port}").parse().unwrap(),
        format!("node-{id}"),
    )
}

/// A previous successful write is not evidence about the current committed state.
#[tokio::test]
async fn scheduler_repairs_a_catalogue_replaced_after_its_last_publication() {
    use reliaburger::cluster::orchestrate::spawn_leader_scheduler;
    use reliaburger::council::types::CouncilResponse;
    use reliaburger::onion::service_id::ServiceId;

    let router = InMemoryRaftRouter::new();
    let council = std::sync::Arc::new(
        CouncilNode::new(
            1,
            fast_council_config(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    router.register(1, &council).await;
    council
        .initialize(BTreeMap::from([(1, node_info(1, 9444))]))
        .await
        .unwrap();
    let mut metrics = council.metrics();
    // A one-voter council elects at once; the bound only catches one that
    // never does (#2955).
    tokio::time::timeout(Duration::from_secs(60), async {
        while metrics.borrow().current_leader != Some(1) {
            metrics.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let response = council
        .write(RaftRequest::AppSpec {
            app_id: reliaburger::meat::AppId::new("api", "default"),
            spec: Box::new(toml::from_str("image = 'example:v1'\nport = 8080").unwrap()),
        })
        .await
        .unwrap();
    assert!(matches!(response, CouncilResponse::Applied { .. }));
    let shutdown = CancellationToken::new();
    let (_members, membership_rx) = watch::channel(Vec::new());
    let (_reports, reports_rx) =
        watch::channel(reliaburger::reporting::aggregator::AggregatedState {
            leadership_epoch: Some(council.current_term()),
            ..Default::default()
        });
    let _admission = spawn_leader_scheduler(
        council.clone(),
        membership_rx,
        reports_rx,
        reliaburger::cluster::orchestrate::LeaderSchedulerSettings {
            dns_required: false,
            reconstruction: Default::default(),
            stale_node_grace: Duration::from_secs(300),
            report_interval: Duration::from_secs(5),
            drain_view: Default::default(),
            volume_transport: reliaburger::moves::VolumeTransport::InsecureOptIn,
        },
        None,
        None,
        shutdown.clone(),
    );
    let service = ServiceId::new("default", "api");
    // A hang guard only (#2801): the repair takes a scheduler tick or two,
    // and the quiet check below runs outside this bound.
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if council
                .desired_state()
                .await
                .endpoint_catalog
                .resolve(&service)
                .is_some()
            {
                break;
            }
            metrics.changed().await.unwrap();
        }
        let observed = council.desired_state().await;
        let expected_generation = observed.endpoint_withdrawals.generation;
        let original = observed.endpoint_catalog;
        let response = council
            .write(RaftRequest::PublishEndpoints {
                expected_generation,
                changes: Box::new(original.changes_to(&Default::default())),
            })
            .await
            .unwrap();
        assert!(matches!(response, CouncilResponse::Applied { .. }));
        let stale = council
            .write(RaftRequest::PublishEndpoints {
                expected_generation,
                changes: Box::new(
                    reliaburger::onion::catalog::EndpointCatalog::default().changes_to(&original),
                ),
            })
            .await
            .unwrap();
        assert!(matches!(stale, CouncilResponse::Refused { .. }));

        loop {
            if council.desired_state().await.endpoint_catalog == original {
                break;
            }
            metrics.changed().await.unwrap();
        }
    })
    .await;
    // Unchanged committed state must not produce a Raft write every tick.
    // The quiet period runs outside the bound above, so a slow repair
    // can't eat into it.
    let quiet = match result {
        Ok(()) => {
            let settled = metrics.borrow().last_applied;
            tokio::time::sleep(Duration::from_secs(3)).await;
            Some((settled, metrics.borrow().last_applied))
        }
        Err(_) => None,
    };
    shutdown.cancel();
    council.shutdown().await.unwrap();
    let (settled, after) = quiet.expect("scheduler trusted an obsolete publication cache");
    assert_eq!(
        after, settled,
        "unchanged committed state was written again"
    );
}

/// Agent nodes endpoint returns gossip membership when cluster is wired.
/// A node whose execution budget job attempts and executors already hold.
/// Its app requests are zero, so before 0.2.0's fix the leader saw an empty
/// node; now its state report carries the job reservations and the leader
/// counts them.
fn job_filled_report(
    name: &str,
    jobs_cpu_millicores: u64,
) -> reliaburger::reporting::types::StateReport {
    reliaburger::reporting::types::StateReport {
        has_buildah: false,
        node_id: NodeId::new(name),
        timestamp: std::time::SystemTime::now(),
        running_apps: vec![],
        cached_specs: vec![],
        rollouts: Vec::new(),
        resource_usage: reliaburger::reporting::types::ResourceUsage {
            cpu_total_millicores: 4000,
            memory_total_mb: 8192,
            ..Default::default()
        },
        event_log: vec![],
        job_reservations: reliaburger::reporting::types::JobReservations {
            cpu_millicores: jobs_cpu_millicores,
            memory_bytes: 0,
        },
        capacity_refusals: Vec::new(),
    }
}

/// An app for [`schedule_after_a_death`]: its name, its spec, its CPU in
/// millicores, and how many replicas node `dead` ran.
type AppOnTheDeadNode<'a> = (&'a str, &'a str, u64, u32);

/// Run the leader's scheduler with node `dead` gone and node `survivor`
/// (4000m, empty) left, until `settled` holds or the wait is over, and return
/// the council's state. A control passes [`NodeState::Alive`] as `dead_is`,
/// and `dead` is then a node like `survivor`.
///
/// The wait is ten passes of the scheduler or more, and well under the 60
/// seconds at which nextest kills a test: one that fails has to say why.
async fn schedule_after_a_death(
    port: u16,
    dead_is: NodeState,
    apps: &[AppOnTheDeadNode<'_>],
    settled: impl Fn(&reliaburger::council::types::DesiredState) -> bool,
) -> reliaburger::council::types::DesiredState {
    use reliaburger::cluster::orchestrate::spawn_leader_scheduler;
    use reliaburger::council::types::CouncilResponse;
    use reliaburger::meat::{AppId, Placement, Resources, SchedulingDecision};

    let router = InMemoryRaftRouter::new();
    let council = std::sync::Arc::new(
        CouncilNode::new(
            1,
            fast_council_config(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    router.register(1, &council).await;
    council
        .initialize(BTreeMap::from([(1, node_info(1, port))]))
        .await
        .unwrap();
    crate::cluster_support::wait_until_leading(&council).await;

    let mut decisions = Vec::new();
    for (name, spec, cpu, on_dead) in apps {
        let app_id = AppId::new(*name, "default");
        let response = council
            .write(RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(toml::from_str(spec).unwrap()),
            })
            .await
            .unwrap();
        assert!(
            matches!(response, CouncilResponse::Applied { .. }),
            "setup: {response:?}"
        );
        if *on_dead > 0 {
            decisions.push(SchedulingDecision {
                app_id,
                placements: (0..*on_dead)
                    .map(|ordinal| Placement {
                        node_id: NodeId::new("dead"),
                        resources: Resources::new(*cpu, 0, 0),
                        ordinal,
                    })
                    .collect(),
            });
        }
    }
    let response = council
        .write(RaftRequest::SchedulingDecisions {
            expected_log_id: council.desired_state().await.last_applied_log,
            decisions,
        })
        .await
        .unwrap();
    assert!(
        matches!(response, CouncilResponse::Applied { .. }),
        "setup: {response:?}"
    );

    let member = |name: &str, port, state| MembershipSnapshot {
        node_id: NodeId::new(name),
        address: addr(port),
        state,
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: BTreeMap::new().into(),
        first_seen: std::time::Instant::now(),
        resources: None,
    };
    let mut reports = reliaburger::reporting::aggregator::AggregatedState {
        leadership_epoch: Some(council.current_term()),
        ..Default::default()
    };
    let reporting: &[&str] = match dead_is {
        NodeState::Alive => &["survivor", "dead"],
        _ => &["survivor"],
    };
    for name in reporting {
        let node = NodeId::new(*name);
        reports
            .reports
            .insert(node.clone(), job_filled_report(name, 0));
        reports.receive_deadlines.insert(
            node.clone(),
            tokio::time::Instant::now() + Duration::from_secs(300),
        );
        reports.capabilities.insert(
            node.clone(),
            reliaburger::reporting::types::NodeCapabilityReport {
                node_id: node.clone(),
                capabilities: reliaburger::meat::cluster_state::NodeCapabilities {
                    containers: true,
                    ..Default::default()
                },
                egress_enforcement: Vec::new(),
                egress_degraded: false,
                egress_affected_workloads: Vec::new(),
            },
        );
        reports.readiness.insert(
            node.clone(),
            reliaburger::reporting::types::NodeReadinessReport {
                node_id: node.clone(),
                evidence: reliaburger::bun::readiness::NodeReadinessEvidence {
                    ready: true,
                    observed_at_unix_ms: 1,
                    subsystems: Vec::new(),
                },
            },
        );
    }
    let (_members, membership_rx) = watch::channel(vec![
        member("survivor", 7001, NodeState::Alive),
        member("dead", 7002, dead_is),
    ]);
    let (_reports, reports_rx) = watch::channel(reports);
    let shutdown = CancellationToken::new();
    let _admission = spawn_leader_scheduler(
        council.clone(),
        membership_rx,
        reports_rx,
        reliaburger::cluster::orchestrate::LeaderSchedulerSettings {
            dns_required: false,
            reconstruction: Default::default(),
            stale_node_grace: Duration::from_secs(300),
            report_interval: Duration::from_secs(5),
            drain_view: Default::default(),
            volume_transport: reliaburger::moves::VolumeTransport::InsecureOptIn,
        },
        None,
        None,
        shutdown.clone(),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let desired = loop {
        let desired = council.desired_state().await;
        if settled(&desired) || tokio::time::Instant::now() >= deadline {
            break desired;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    shutdown.cancel();
    council.shutdown().await.unwrap();
    desired
}

/// The nodes `name`'s replicas are recorded on.
fn nodes_of(desired: &reliaburger::council::types::DesiredState, name: &str) -> Vec<String> {
    desired
        .scheduling
        .get(&reliaburger::meat::AppId::new(name, "default"))
        .into_iter()
        .flatten()
        .map(|placement| placement.node_id.0.clone())
        .collect()
}

/// App `pair` lost both replicas with the dead node and only one fits
/// elsewhere, so the other stays recorded on `dead` until there's room. That
/// must not stop the pass: `moved`, which lost its only replica, and `fresh`,
/// which never ran there, both fit on the survivor.
#[tokio::test]
async fn a_replica_left_on_a_dead_node_does_not_stop_the_others_moving() {
    let desired = schedule_after_a_death(
        9446,
        NodeState::Dead,
        &[
            (
                "pair",
                "image = 'example:v1'\nreplicas = 2\ncpu = '2500m'",
                2500,
                2,
            ),
            ("moved", "image = 'example:v1'\ncpu = '500m'", 500, 1),
            ("fresh", "image = 'example:v1'\ncpu = '500m'", 500, 0),
        ],
        // The shortfall is written after the placements, so wait for both.
        |desired| nodes_of(desired, "fresh") == ["survivor"] && !desired.unschedulable.is_empty(),
    )
    .await;

    // The planner ran and found room for one of two. Without this, the test
    // would only show a scheduler that never got going.
    let short = desired
        .unschedulable
        .get(&reliaburger::meat::AppId::new("pair", "default"))
        .expect("setup: the scheduler never planned `pair`");
    assert_eq!((short.placed, short.wanted), (1, 2), "setup: {short:?}");
    let pair = nodes_of(&desired, "pair");
    assert!(
        pair.contains(&"dead".to_string()),
        "setup: no replica was left on the dead node: {pair:?}"
    );

    assert_eq!(
        nodes_of(&desired, "fresh"),
        ["survivor"],
        "an app that has nothing to do with the dead node was never placed"
    );
    assert_eq!(nodes_of(&desired, "moved"), ["survivor"]);
    assert!(
        pair.contains(&"survivor".to_string()),
        "one `pair` replica fits, and was never moved: {pair:?}"
    );
}

/// A volume app with one replica on node `dead`, scaled to two since.
const SCALED_DB: AppOnTheDeadNode<'_> = (
    "db",
    "image = 'example:v1'\nreplicas = 2\ncpu = '500m'\n\
     [[volumes]]\npath = '/data'",
    500,
    1,
);

/// The same app with its one replica, raised from 500m to 1000m since.
const RESIZED_DB: AppOnTheDeadNode<'_> = (
    "db",
    "image = 'example:v1'\ncpu = '1000m'\n\
     [[volumes]]\npath = '/data'",
    500,
    1,
);

/// App `db` keeps its replica on the dead node on purpose: its volume is
/// there. Someone scales it to two meanwhile. There's room for everything,
/// and an unrelated app still has to be placed.
#[tokio::test]
async fn scaling_a_volume_app_whose_node_is_down_does_not_stop_other_apps() {
    let desired = schedule_after_a_death(
        9447,
        NodeState::Dead,
        &[
            SCALED_DB,
            ("fresh", "image = 'example:v1'\ncpu = '500m'", 500, 0),
        ],
        |desired| nodes_of(desired, "fresh") == ["survivor"],
    )
    .await;

    assert!(
        desired.unschedulable.is_empty(),
        "setup: something didn't fit: {:?}",
        desired.unschedulable
    );
    assert_eq!(
        nodes_of(&desired, "fresh"),
        ["survivor"],
        "an app that has nothing to do with the dead node was never placed"
    );
    // Without the new replica the pass never named the dead node, and this
    // test would show nothing.
    let mut db = nodes_of(&desired, "db");
    db.sort();
    assert_eq!(db, ["dead", "survivor"]);
}

/// App `db` keeps its one replica on the dead node, where its volume is, and
/// someone raises its CPU meanwhile. The pass then records the new size on
/// the dead node, which must not stop an unrelated app being placed.
#[tokio::test]
async fn resizing_a_volume_app_whose_node_is_down_does_not_stop_other_apps() {
    let desired = schedule_after_a_death(
        9448,
        NodeState::Dead,
        &[
            RESIZED_DB,
            ("fresh", "image = 'example:v1'\ncpu = '500m'", 500, 0),
        ],
        |desired| nodes_of(desired, "fresh") == ["survivor"],
    )
    .await;

    assert_eq!(
        nodes_of(&desired, "fresh"),
        ["survivor"],
        "an app that has nothing to do with the dead node was never placed"
    );
    let db = &desired.scheduling[&reliaburger::meat::AppId::new("db", "default")];
    assert_eq!(db.len(), 1);
    assert_eq!(db[0].node_id, NodeId::new("dead"));
    assert_eq!(
        db[0].resources.cpu_millicores, 1000,
        "the new size wasn't recorded, so the pass may never have named the dead node"
    );
}

/// A control for the two tests above: the same dead node and the same app,
/// which nobody has changed. The new app is placed, so what stops it there
/// is the change, and the scheduler does run with this setup.
#[tokio::test]
async fn an_unchanged_volume_app_whose_node_is_down_does_not_stop_other_apps() {
    let unchanged = (
        "db",
        "image = 'example:v1'\ncpu = '500m'\n[[volumes]]\npath = '/data'",
        500,
        1,
    );
    let desired = schedule_after_a_death(
        9451,
        NodeState::Dead,
        &[
            unchanged,
            ("fresh", "image = 'example:v1'\ncpu = '500m'", 500, 0),
        ],
        |desired| nodes_of(desired, "fresh") == ["survivor"],
    )
    .await;

    assert_eq!(nodes_of(&desired, "fresh"), ["survivor"]);
    assert_eq!(nodes_of(&desired, "db"), ["dead"]);
}

/// More controls for the two tests above: the same changes while `db`'s node
/// is alive. The new app is placed, so what stops it there is the dead node
/// and not the setup.
#[tokio::test]
async fn a_changed_volume_app_on_a_live_node_does_not_stop_other_apps() {
    for (port, db, replicas, cpu) in [(9449, SCALED_DB, 2, 500), (9450, RESIZED_DB, 1, 1000)] {
        let desired = schedule_after_a_death(
            port,
            NodeState::Alive,
            &[db, ("fresh", "image = 'example:v1'\ncpu = '500m'", 500, 0)],
            |desired| !nodes_of(desired, "fresh").is_empty(),
        )
        .await;

        assert_eq!(nodes_of(&desired, "fresh").len(), 1, "cpu {cpu}");
        let db = &desired.scheduling[&reliaburger::meat::AppId::new("db", "default")];
        assert_eq!(db.len(), replicas);
        assert!(db.iter().any(|p| p.node_id == NodeId::new("dead")));
        assert!(db.iter().all(|p| p.resources.cpu_millicores == cpu));
    }
}

/// Apps and jobs share each node's execution budget. With one node full of
/// job attempts and another idle, the leader puts a new app replica on the
/// idle one instead of on the node where it could never start.
#[tokio::test]
async fn an_app_deploys_beside_a_job_filled_node_on_another_node() {
    use reliaburger::cluster::orchestrate::spawn_leader_scheduler;

    let router = InMemoryRaftRouter::new();
    let council = std::sync::Arc::new(
        CouncilNode::new(
            1,
            fast_council_config(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    router.register(1, &council).await;
    council
        .initialize(BTreeMap::from([(1, node_info(1, 9445))]))
        .await
        .unwrap();
    let mut metrics = council.metrics();
    // A one-voter council elects at once; the bound only catches one that
    // never does (#2955).
    tokio::time::timeout(Duration::from_secs(60), async {
        while metrics.borrow().current_leader != Some(1) {
            metrics.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    let members: Vec<_> = [("full", 7001), ("idle", 7002)]
        .into_iter()
        .map(|(name, port)| MembershipSnapshot {
            node_id: NodeId::new(name),
            address: addr(port),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: BTreeMap::new().into(),
            first_seen: std::time::Instant::now(),
            resources: None,
        })
        .collect();
    let mut reports = reliaburger::reporting::aggregator::AggregatedState {
        leadership_epoch: Some(council.current_term()),
        ..Default::default()
    };
    for (name, jobs) in [("full", 4000), ("idle", 0)] {
        let node = NodeId::new(name);
        reports
            .reports
            .insert(node.clone(), job_filled_report(name, jobs));
        reports.receive_deadlines.insert(
            node.clone(),
            tokio::time::Instant::now() + Duration::from_secs(300),
        );
        // Both nodes run containers, so the image app may go to either
        // (#914).
        reports.capabilities.insert(
            node.clone(),
            reliaburger::reporting::types::NodeCapabilityReport {
                node_id: node.clone(),
                capabilities: reliaburger::meat::cluster_state::NodeCapabilities {
                    containers: true,
                    ..Default::default()
                },
                egress_enforcement: Vec::new(),
                egress_degraded: false,
                egress_affected_workloads: Vec::new(),
            },
        );
        reports.readiness.insert(
            node.clone(),
            reliaburger::reporting::types::NodeReadinessReport {
                node_id: node,
                evidence: reliaburger::bun::readiness::NodeReadinessEvidence {
                    ready: true,
                    observed_at_unix_ms: 1,
                    subsystems: Vec::new(),
                },
            },
        );
    }
    let (_members, membership_rx) = watch::channel(members);
    let (_reports, reports_rx) = watch::channel(reports);
    let shutdown = CancellationToken::new();
    let admission = spawn_leader_scheduler(
        council.clone(),
        membership_rx,
        reports_rx,
        reliaburger::cluster::orchestrate::LeaderSchedulerSettings {
            dns_required: false,
            reconstruction: Default::default(),
            stale_node_grace: Duration::from_secs(300),
            report_interval: Duration::from_secs(5),
            drain_view: Default::default(),
            volume_transport: reliaburger::moves::VolumeTransport::InsecureOptIn,
        },
        None,
        None,
        shutdown.clone(),
    );

    let app = reliaburger::meat::AppId::new("web", "default");
    council
        .write(RaftRequest::AppSpec {
            app_id: app.clone(),
            spec: Box::new(toml::from_str("image = 'example:v1'\ncpu = '1000m'").unwrap()),
        })
        .await
        .unwrap();
    // A hang guard: the scheduler places it or never does (#2955).
    let placed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(placements) = council.desired_state().await.scheduling.get(&app)
                && !placements.is_empty()
            {
                return placements
                    .iter()
                    .map(|placement| placement.node_id.0.clone())
                    .collect::<Vec<_>>();
            }
            metrics.changed().await.unwrap();
        }
    })
    .await;

    // #1682: a proposal's forecast asks the same live loop for a dry run.
    // The idle node holds four 1000m replicas and web already has one
    // there, so a scale to 3 places both new ones on it. A scale to 10
    // fills idle's free room with three, then (#1967) four more on the
    // room the full node's job work would yield, and can't place 2 of its
    // 9 new ones. Nothing is committed.
    let scaled = |replicas: u32| reliaburger::cluster::capacity::ForecastApp {
        app_id: app.clone(),
        spec: Some(
            toml::from_str(&format!(
                "image = 'example:v1'\ncpu = '1000m'\nreplicas = {replicas}"
            ))
            .unwrap(),
        ),
        stopped: false,
    };
    let three = admission.forecast(vec![scaled(3)]).await.unwrap();
    assert_eq!(three[0].1.nodes, [NodeId::new("idle"), NodeId::new("idle")]);
    assert_eq!(three[0].1.unplaced, 0);
    let ten = admission.forecast(vec![scaled(10)]).await.unwrap();
    assert_eq!(
        ten[0]
            .1
            .nodes
            .iter()
            .filter(|node| node.0 == "full")
            .count(),
        4
    );
    assert_eq!(ten[0].1.nodes.len(), 7);
    assert_eq!(ten[0].1.unplaced, 2);
    assert!(ten[0].1.reason.is_some());
    assert_eq!(
        council.desired_state().await.scheduling[&app].len(),
        1,
        "a forecast commits nothing"
    );

    shutdown.cancel();
    council.shutdown().await.unwrap();
    assert_eq!(placed.expect("the app was never placed"), ["idle"]);
}

/// A one-voter council that leads, for a test that runs the leader's loop
/// without a node behind it.
async fn lone_leader(port: u16) -> std::sync::Arc<CouncilNode> {
    let router = InMemoryRaftRouter::new();
    let council = std::sync::Arc::new(
        CouncilNode::new(
            1,
            fast_council_config(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    router.register(1, &council).await;
    council
        .initialize(BTreeMap::from([(1, node_info(1, port))]))
        .await
        .unwrap();
    let mut metrics = council.metrics();
    tokio::time::timeout(Duration::from_secs(60), async {
        while metrics.borrow().current_leader != Some(1) {
            metrics.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    council
}

/// Everything the leader wants to hear from `node` before it places an app
/// there: a fresh report with room for `cpu_millicores`, what it can run,
/// and that it's ready.
fn report_ready(
    reports: &mut reliaburger::reporting::aggregator::AggregatedState,
    node: &NodeId,
    cpu_millicores: u32,
) {
    let mut report = job_filled_report(&node.0, 0);
    report.resource_usage.cpu_total_millicores = cpu_millicores;
    reports.reports.insert(node.clone(), report);
    reports.receive_deadlines.insert(
        node.clone(),
        tokio::time::Instant::now() + Duration::from_secs(300),
    );
    reports.capabilities.insert(
        node.clone(),
        reliaburger::reporting::types::NodeCapabilityReport {
            node_id: node.clone(),
            capabilities: reliaburger::meat::cluster_state::NodeCapabilities {
                containers: true,
                ..Default::default()
            },
            egress_enforcement: Vec::new(),
            egress_degraded: false,
            egress_affected_workloads: Vec::new(),
        },
    );
    reports.readiness.insert(
        node.clone(),
        reliaburger::reporting::types::NodeReadinessReport {
            node_id: node.clone(),
            evidence: reliaburger::bun::readiness::NodeReadinessEvidence {
                ready: true,
                observed_at_unix_ms: 1,
                subsystems: Vec::new(),
            },
        },
    );
}

/// Run the leader's loop over `members` and `reports` until `shutdown`.
fn lead_with_reports(
    council: &std::sync::Arc<CouncilNode>,
    members: watch::Receiver<Vec<MembershipSnapshot>>,
    reports: watch::Receiver<reliaburger::reporting::aggregator::AggregatedState>,
    shutdown: &CancellationToken,
) {
    reliaburger::cluster::orchestrate::spawn_leader_scheduler(
        council.clone(),
        members,
        reports,
        reliaburger::cluster::orchestrate::LeaderSchedulerSettings {
            dns_required: false,
            reconstruction: Default::default(),
            stale_node_grace: Duration::from_secs(300),
            report_interval: Duration::from_secs(5),
            drain_view: Default::default(),
            volume_transport: reliaburger::moves::VolumeTransport::InsecureOptIn,
        },
        None,
        None,
        shutdown.clone(),
    );
}

/// The nodes `app` is placed on.
async fn placed_on(council: &CouncilNode, app: &reliaburger::meat::AppId) -> Vec<String> {
    council
        .desired_state()
        .await
        .scheduling
        .get(app)
        .map(|placements| placements.iter().map(|p| p.node_id.0.clone()).collect())
        .unwrap_or_default()
}

/// #3374: the leader acts on a new spec, and on a report with news, when
/// they arrive. Each round needs one pass for the spec, which fits nowhere
/// yet, and one for the report that makes room. On the tick alone that's
/// two ticks of two seconds a round, and with only one of them working,
/// one tick.
#[tokio::test]
async fn the_leader_acts_on_a_spec_and_on_a_report_without_waiting_for_its_tick() {
    const ROUNDS: u64 = 5;
    let council = lone_leader(9447).await;
    let mut metrics = council.metrics();

    let node = NodeId::new("only");
    let member = MembershipSnapshot {
        node_id: node.clone(),
        address: addr(7001),
        state: NodeState::Alive,
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: BTreeMap::new().into(),
        first_seen: std::time::Instant::now(),
        resources: None,
    };
    let mut reports = reliaburger::reporting::aggregator::AggregatedState {
        leadership_epoch: Some(council.current_term()),
        ..Default::default()
    };
    report_ready(&mut reports, &node, 1000);
    let (_members, membership_rx) = watch::channel(vec![member]);
    let (reports, reports_rx) = watch::channel(reports);
    let shutdown = CancellationToken::new();
    lead_with_reports(&council, membership_rx, reports_rx, &shutdown);

    let router = crate::rollout_failed::api_router(&council);
    // A hang guard; the time is checked below. Round 0 only sees the
    // leader past its learning period.
    let took = tokio::time::timeout(Duration::from_secs(60), async {
        let mut rounds = Vec::new();
        for round in 0..=ROUNDS {
            let began = tokio::time::Instant::now();
            let app = reliaburger::meat::AppId::new(format!("web-{round}"), "default");
            // Through the API: what it commits isn't a bare app spec.
            crate::rollout_failed::apply(
                &router,
                &format!("[app.web-{round}]\nimage = 'example:v1'\ncpu = '900m'\n"),
            )
            .await;
            if round > 0 {
                while !council
                    .desired_state()
                    .await
                    .unschedulable
                    .contains_key(&app)
                {
                    metrics.changed().await.unwrap();
                }
                reports.send_modify(|state| {
                    let report = state.reports.get_mut(&node).unwrap();
                    report.resource_usage.cpu_total_millicores += 1000;
                    state.news += 1;
                });
            }
            while council
                .desired_state()
                .await
                .scheduling
                .get(&app)
                .is_none_or(|placements| placements.is_empty())
            {
                metrics.changed().await.unwrap();
            }
            if round > 0 {
                rounds.push(began.elapsed());
            } else {
                // For ten seconds after its election, the leader leaves new
                // specs to the tick.
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
        rounds
    })
    .await;

    shutdown.cancel();
    council.shutdown().await.unwrap();
    let rounds = took.expect("an app was never placed");
    // With either half broken, every round waits for a tick and takes about
    // two seconds. So one quick round is proof enough, and a busy machine
    // may be slow in the others.
    let fastest = rounds.iter().min().unwrap();
    assert!(
        *fastest < Duration::from_secs(1),
        "the leader waited for its tick in every round: {rounds:?}"
    );
}

/// #3374 makes the leader act on news at once, and #3454 was about acting
/// too soon. A node is back in the member list through another node's
/// gossip, so its labels aren't known yet, but it has reported. Then news
/// from a second node wakes the leader. That pass must leave a volume app on
/// its home, though the second node has the label the app requires.
///
/// An app without a volume runs beside it. Since #3457 a volume app stays
/// whatever its node's labels are, so only the other one shows a leader that
/// reads "not known yet" as "none": it would restart there for nothing.
///
/// In each round the same pass has to place another app, so the test can't
/// pass because no pass ran. The fastest round shows that the wake ran it,
/// and not the tick.
#[tokio::test]
async fn an_early_pass_leaves_a_volume_app_on_a_node_whose_labels_are_not_known_yet() {
    use reliaburger::meat::AppId;

    const ROUNDS: u32 = 5;
    let council = lone_leader(9448).await;
    let mut metrics = council.metrics();
    let (home, spare) = (NodeId::new("home"), NodeId::new("spare"));
    let label = |key: &str, value: &str| (key.to_string(), value.to_string());
    let home_labels = BTreeMap::from([label("disk", "ssd")]);
    let spare_labels = BTreeMap::from([label("disk", "ssd"), label("role", "web")]);

    // Built by gossip's own table, as the leader's are: an update that
    // another node relays brings a member without its labels.
    let members_with = |known: &[(&NodeId, &BTreeMap<String, String>)], all: &[&NodeId]| {
        let mut table = reliaburger::mustard::membership::MembershipTable::new();
        for (port, node) in (7001..).zip(all) {
            table.apply_update(
                &reliaburger::mustard::message::MembershipUpdate {
                    node_id: (*node).clone(),
                    address: addr(port),
                    state: NodeState::Alive,
                    incarnation: 1,
                },
                std::time::Instant::now(),
            );
        }
        for (node, labels) in known {
            table.set_labels(node, labels);
        }
        table.snapshot()
    };
    let only_home = members_with(&[(&home, &home_labels)], &[&home]);
    let both_known = members_with(
        &[(&home, &home_labels), (&spare, &spare_labels)],
        &[&home, &spare],
    );
    let home_unlabelled = members_with(&[(&spare, &spare_labels)], &[&home, &spare]);

    let mut reports = reliaburger::reporting::aggregator::AggregatedState {
        leadership_epoch: Some(council.current_term()),
        ..Default::default()
    };
    report_ready(&mut reports, &home, 4000);
    // Room for the two apps on `home`, and for none of the others. Each
    // round leaves 100m spare, which mustn't add up to room for the next one.
    report_ready(&mut reports, &spare, 400);
    let (members, membership_rx) = watch::channel(only_home);
    let (reports, reports_rx) = watch::channel(reports);
    let shutdown = CancellationToken::new();
    lead_with_reports(&council, membership_rx, reports_rx, &shutdown);

    let router = crate::rollout_failed::api_router(&council);
    let db = AppId::new("db", "default");
    let stateless = AppId::new("stateless", "default");
    let rounds = tokio::time::timeout(Duration::from_secs(60), async {
        crate::rollout_failed::apply(
            &router,
            "[app.db]\nimage = 'example:v1'\ncpu = '100m'\n\n\
             [[app.db.volumes]]\npath = '/data'\n\n\
             [app.db.placement]\nrequired = ['disk=ssd']\n\n\
             [app.stateless]\nimage = 'example:v1'\ncpu = '100m'\n\n\
             [app.stateless.placement]\nrequired = ['disk=ssd']\n",
        )
        .await;
        for app in [&db, &stateless] {
            while placed_on(&council, app).await != ["home"] {
                metrics.changed().await.unwrap();
            }
        }

        let mut rounds = Vec::new();
        for round in 0..ROUNDS {
            members.send_replace(both_known.clone());
            let web = AppId::new(format!("web-{round}"), "default");
            crate::rollout_failed::apply(
                &router,
                &format!(
                    "[app.web-{round}]\nimage = 'example:v1'\ncpu = '900m'\n\n\
                     [app.web-{round}.placement]\nrequired = ['role=web']\n"
                ),
            )
            .await;
            while !council
                .desired_state()
                .await
                .unschedulable
                .contains_key(&web)
            {
                metrics.changed().await.unwrap();
            }

            members.send_replace(home_unlabelled.clone());
            let began = tokio::time::Instant::now();
            reports.send_modify(|state| {
                let report = state.reports.get_mut(&spare).unwrap();
                report.resource_usage.cpu_total_millicores += 1000;
                state.news += 1;
            });
            while placed_on(&council, &web).await.is_empty() {
                metrics.changed().await.unwrap();
            }
            rounds.push(began.elapsed());
            assert_eq!(
                placed_on(&council, &db).await,
                ["home"],
                "round {round}: the volume app left its data"
            );
            assert_eq!(
                placed_on(&council, &stateless).await,
                ["home"],
                "round {round}: labels not known yet were read as none"
            );
        }
        rounds
    })
    .await;

    shutdown.cancel();
    council.shutdown().await.unwrap();
    let rounds = rounds.expect("an app was never placed");
    let fastest = rounds.iter().min().unwrap();
    assert!(
        *fastest < Duration::from_secs(1),
        "the tick ran every pass, and not the wake: {rounds:?}"
    );
}

/// A live member as the leader's gossip shows it, with no labels.
fn live_member(node: &NodeId, port: u16) -> MembershipSnapshot {
    MembershipSnapshot {
        node_id: node.clone(),
        address: addr(port),
        state: NodeState::Alive,
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: BTreeMap::new().into(),
        first_seen: std::time::Instant::now(),
        resources: None,
    }
}

/// #3374 makes the leader act on a new spec at once. A leader that has just
/// taken over still waits for the nodes it knows (the learning period):
/// placed early, all of the app would land on the nodes that had reported.
#[tokio::test]
async fn a_new_leader_places_nothing_early_while_a_node_it_knows_has_not_reported() {
    let council = lone_leader(9449).await;
    let mut metrics = council.metrics();
    let (heard, silent) = (NodeId::new("heard"), NodeId::new("silent"));
    let mut reports = reliaburger::reporting::aggregator::AggregatedState {
        leadership_epoch: Some(council.current_term()),
        ..Default::default()
    };
    report_ready(&mut reports, &heard, 4000);
    let (_members, membership_rx) =
        watch::channel(vec![live_member(&heard, 7001), live_member(&silent, 7002)]);
    let (reports, reports_rx) = watch::channel(reports);
    let shutdown = CancellationToken::new();
    lead_with_reports(&council, membership_rx, reports_rx, &shutdown);

    let router = crate::rollout_failed::api_router(&council);
    let web = reliaburger::meat::AppId::new("web", "default");
    crate::rollout_failed::apply(&router, "[app.web]\nimage = 'example:v1'\nreplicas = 2\n").await;
    // Wake the leader early too: a spec alone doesn't, right after an
    // election.
    reports.send_modify(|state| state.news += 1);
    // Longer than the wake and the tick take, and far shorter than the
    // learning period's own 15 s limit.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let early = placed_on(&council, &web).await;

    reports.send_modify(|state| {
        report_ready(state, &silent, 4000);
        state.news += 1;
    });
    let placed = tokio::time::timeout(Duration::from_secs(30), async {
        while placed_on(&council, &web).await.is_empty() {
            metrics.changed().await.unwrap();
        }
        placed_on(&council, &web).await
    })
    .await;

    shutdown.cancel();
    council.shutdown().await.unwrap();
    assert!(early.is_empty(), "placed before silent reported: {early:?}");
    let mut placed = placed.expect("web was never placed");
    placed.sort();
    assert_eq!(placed, ["heard", "silent"]);
}

/// What the manual says to do with an app applied before the other nodes
/// joined: all of it stays on the first node, and scaling it down to one
/// and back up spreads it.
#[tokio::test]
async fn scaling_down_and_up_spreads_an_app_that_landed_on_one_node() {
    use tower::ServiceExt;

    let council = lone_leader(9450).await;
    let mut metrics = council.metrics();
    let nodes = ["first", "second", "third"].map(NodeId::new);
    let mut reports = reliaburger::reporting::aggregator::AggregatedState {
        leadership_epoch: Some(council.current_term()),
        ..Default::default()
    };
    report_ready(&mut reports, &nodes[0], 4000);
    let (members, membership_rx) = watch::channel(vec![live_member(&nodes[0], 7001)]);
    let (reports, reports_rx) = watch::channel(reports);
    let shutdown = CancellationToken::new();
    lead_with_reports(&council, membership_rx, reports_rx, &shutdown);

    let router = crate::rollout_failed::api_router(&council);
    let web = reliaburger::meat::AppId::new("web", "default");
    let spread = tokio::time::timeout(Duration::from_secs(60), async {
        crate::rollout_failed::apply(&router, "[app.web]\nimage = 'example:v1'\nreplicas = 3\n")
            .await;
        while placed_on(&council, &web).await.len() != 3 {
            metrics.changed().await.unwrap();
        }
        assert_eq!(placed_on(&council, &web).await, ["first"; 3]);

        // The others join and report: nothing moves by itself.
        members.send_replace(
            (7001..)
                .zip(&nodes)
                .map(|(port, node)| live_member(node, port))
                .collect(),
        );
        reports.send_modify(|state| {
            report_ready(state, &nodes[1], 4000);
            report_ready(state, &nodes[2], 4000);
            state.news += 1;
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(placed_on(&council, &web).await, ["first"; 3]);

        for replicas in [1, 3] {
            let request = axum::http::Request::post("/v1/scale/web/default")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(format!(
                    "{{\"replicas\":{replicas}}}"
                )))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert!(response.status().is_success(), "{}", response.status());
            while placed_on(&council, &web).await.len() != replicas {
                metrics.changed().await.unwrap();
            }
        }
        let mut spread = placed_on(&council, &web).await;
        spread.sort();
        spread
    })
    .await;

    shutdown.cancel();
    council.shutdown().await.unwrap();
    assert_eq!(
        spread.expect("web never reached its count"),
        ["first", "second", "third"]
    );
}

/// The leader's tick publishes the endpoint catalogue before it plans. The
/// pass must be planned from state read after that write: planned from the
/// state read before it, the council refuses it ("admission revision
/// changed") and every placement waits a tick (#2369).
#[tokio::test]
async fn a_pass_is_admitted_in_the_tick_that_also_publishes_the_catalogue() {
    use reliaburger::cluster::orchestrate::spawn_leader_scheduler;
    use reliaburger::meat::types::{Placement, Resources, SchedulingDecision};
    use reliaburger::reporting::types::{AppResourceUsage, ReportHealthStatus, RunningApp};

    let router = InMemoryRaftRouter::new();
    let council = std::sync::Arc::new(
        CouncilNode::new(
            1,
            fast_council_config(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    router.register(1, &council).await;
    council
        .initialize(BTreeMap::from([(1, node_info(1, 9446))]))
        .await
        .unwrap();
    let mut metrics = council.metrics();
    // A one-voter council elects at once; the bound only catches one that
    // never does (#2955).
    tokio::time::timeout(Duration::from_secs(60), async {
        while metrics.borrow().current_leader != Some(1) {
            metrics.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // `api` runs healthy on `idle`, so the first tick has a backend the
    // committed (empty) catalogue lacks. `web` has no placement yet.
    let api = reliaburger::meat::AppId::new("api", "default");
    let web = reliaburger::meat::AppId::new("web", "default");
    council
        .write(RaftRequest::AppSpec {
            app_id: api.clone(),
            spec: Box::new(toml::from_str("image = 'example:v1'\nport = 8080").unwrap()),
        })
        .await
        .unwrap();
    let placed = crate::admission_fixture::write_admission_fixture(
        &council,
        RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: api.clone(),
            placements: vec![Placement {
                node_id: NodeId::new("idle"),
                resources: Resources::default(),
                ordinal: 0,
            }],
        }),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            placed,
            reliaburger::council::types::CouncilResponse::Applied { .. }
        ),
        "{placed:?}"
    );
    council
        .write(RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(toml::from_str("image = 'example:v1'").unwrap()),
        })
        .await
        .unwrap();

    let members = vec![MembershipSnapshot {
        node_id: NodeId::new("idle"),
        address: addr(7003),
        state: NodeState::Alive,
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: BTreeMap::new().into(),
        first_seen: std::time::Instant::now(),
        resources: None,
    }];
    let mut reports = reliaburger::reporting::aggregator::AggregatedState {
        leadership_epoch: Some(council.current_term()),
        ..Default::default()
    };
    let node = NodeId::new("idle");
    let mut report = job_filled_report("idle", 0);
    report.running_apps.push(RunningApp {
        execution: None,
        app_name: "api".to_string(),
        namespace: "default".to_string(),
        instance_id: 0,
        image: "example:v1".to_string(),
        port: Some(31080),
        health_status: ReportHealthStatus::Healthy,
        uptime: Duration::from_secs(5),
        resource_usage: AppResourceUsage::default(),
    });
    reports.reports.insert(node.clone(), report);
    reports.receive_deadlines.insert(
        node.clone(),
        tokio::time::Instant::now() + Duration::from_secs(300),
    );
    reports.capabilities.insert(
        node.clone(),
        reliaburger::reporting::types::NodeCapabilityReport {
            node_id: node.clone(),
            capabilities: reliaburger::meat::cluster_state::NodeCapabilities {
                containers: true,
                ..Default::default()
            },
            egress_enforcement: Vec::new(),
            egress_degraded: false,
            egress_affected_workloads: Vec::new(),
        },
    );
    reports.readiness.insert(
        node.clone(),
        reliaburger::reporting::types::NodeReadinessReport {
            node_id: node,
            evidence: reliaburger::bun::readiness::NodeReadinessEvidence {
                ready: true,
                observed_at_unix_ms: 1,
                subsystems: Vec::new(),
            },
        },
    );
    let (_members, membership_rx) = watch::channel(members);
    let (_reports, reports_rx) = watch::channel(reports);
    let shutdown = CancellationToken::new();
    let started = tokio::time::Instant::now();
    let _admission = spawn_leader_scheduler(
        council.clone(),
        membership_rx,
        reports_rx,
        reliaburger::cluster::orchestrate::LeaderSchedulerSettings {
            dns_required: false,
            reconstruction: Default::default(),
            stale_node_grace: Duration::from_secs(300),
            report_interval: Duration::from_secs(5),
            drain_view: Default::default(),
            volume_transport: reliaburger::moves::VolumeTransport::InsecureOptIn,
        },
        None,
        None,
        shutdown.clone(),
    );

    // The first tick fires at once; the second only once the scheduler's
    // 2 s interval, which starts after `started`, has passed. So anything
    // placed by `started` + 2 s was placed by the first tick: the whole
    // interval is the bound, not a guess at how long a tick takes (#2955).
    let placed = tokio::time::timeout_at(started + Duration::from_secs(2), async {
        loop {
            let desired = council.desired_state().await;
            if desired.scheduling.get(&web).is_some_and(|p| !p.is_empty()) {
                return desired;
            }
            metrics.changed().await.unwrap();
        }
    })
    .await;
    let elapsed = started.elapsed();
    shutdown.cancel();
    council.shutdown().await.unwrap();
    let desired = placed.unwrap_or_else(|_| {
        panic!("web was not placed by the first tick ({elapsed:?} after the scheduler started)")
    });
    assert!(
        desired
            .endpoint_catalog
            .services
            .contains_key("default__api"),
        "the same tick published the catalogue: {:?}",
        desired.endpoint_catalog.services.keys().collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn agent_nodes_returns_membership() {
    let shutdown = CancellationToken::new();

    // Create a membership watch channel with some data
    let snapshots = vec![
        MembershipSnapshot {
            node_id: NodeId::new("node-1"),
            address: addr(9443),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: true,
            is_leader: true,
            labels: BTreeMap::from([("zone".to_string(), "us-east".to_string())]).into(),
            first_seen: std::time::Instant::now(),
            resources: None,
        },
        MembershipSnapshot {
            node_id: NodeId::new("node-2"),
            address: addr(9444),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: BTreeMap::new().into(),
            first_seen: std::time::Instant::now(),
            resources: None,
        },
    ];
    let (_membership_tx, membership_rx) = watch::channel(snapshots);

    let (_snapshot_tx, snapshot_rx) = mpsc::channel(16);
    let (cmd_tx, cmd_rx) = mpsc::channel(256);

    let cluster = ClusterHandle {
        local_node_id: NodeId::new("node-1"),
        membership_rx,
        raft_metrics_rx: None,
        council: None,
        snapshot_rx,
        report_wake: Default::default(),
        wrapping_ikm: None,
        partition_blocklists: Default::default(),
        crl_handle: Default::default(),
    };

    let grill = ProcessGrill::new();
    let port_allocator = PortAllocator::new(50000, 51000);
    let volumes = tempfile::tempdir().unwrap();
    let mut agent = BunAgent::with_cluster(
        grill,
        port_allocator,
        cmd_rx,
        shutdown.clone(),
        cluster,
        "default".to_string(),
    );
    // Co-located test agents must not touch the shared host firewall.
    agent.set_perimeter_enabled(false);
    agent.set_volumes_dir(volumes.path().to_path_buf());

    let handle = tokio::spawn(async move { agent.run().await });

    // Query nodes
    let (resp_tx, resp_rx) = oneshot::channel();
    cmd_tx
        .send(AgentCommand::Nodes {
            down: Vec::new(),
            response: resp_tx,
        })
        .await
        .unwrap();
    let nodes = resp_rx.await.unwrap();

    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].node_id, "node-1");
    assert_eq!(nodes[0].state, "alive");
    assert!(nodes[0].is_leader);
    assert_eq!(nodes[0].labels.get("zone").unwrap(), "us-east");
    assert_eq!(nodes[1].node_id, "node-2");
    assert!(!nodes[1].is_council);

    shutdown.cancel();
    let _ = handle.await;
}

/// Agent council endpoint returns Raft state when council is wired.
#[tokio::test]
async fn agent_council_returns_raft_state() {
    let shutdown = CancellationToken::new();

    // Set up a single-node Raft cluster
    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let council = CouncilNode::new(
        1,
        fast_council_config(),
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    router.register(1, &council).await;

    let mut members = BTreeMap::new();
    members.insert(1, node_info(1, 9444));
    council.initialize(members).await.unwrap();

    let mut metrics = council.metrics();
    // A one-voter council elects at once; the bound only catches one that
    // never does (#2955).
    tokio::time::timeout(Duration::from_secs(60), async {
        while metrics.borrow().current_leader != Some(1) {
            metrics.changed().await.unwrap();
        }
    })
    .await
    .expect("single-node council did not elect itself");

    // Write an app
    council
        .write(RaftRequest::AppSpec {
            app_id: reliaburger::meat::AppId::new("web", "prod"),
            spec: Box::new(toml::from_str(r#"image = "test:v1""#).unwrap()),
        })
        .await
        .unwrap();

    let council = std::sync::Arc::new(council);
    let raft_metrics_rx = council.metrics();

    let (_membership_tx, membership_rx) = watch::channel(vec![]);
    let (_snapshot_tx, snapshot_rx) = mpsc::channel(16);
    let (cmd_tx, cmd_rx) = mpsc::channel(256);

    let cluster = ClusterHandle {
        local_node_id: NodeId::new("node-1"),
        membership_rx,
        raft_metrics_rx: Some(raft_metrics_rx),
        council: Some(council.clone()),
        snapshot_rx,
        report_wake: Default::default(),
        wrapping_ikm: None,
        partition_blocklists: Default::default(),
        crl_handle: Default::default(),
    };

    let grill = ProcessGrill::new();
    let port_allocator = PortAllocator::new(50000, 51000);
    let volumes = tempfile::tempdir().unwrap();
    let mut agent = BunAgent::with_cluster(
        grill,
        port_allocator,
        cmd_rx,
        shutdown.clone(),
        cluster,
        "default".to_string(),
    );
    // Co-located test agents must not touch the shared host firewall.
    agent.set_perimeter_enabled(false);
    agent.set_volumes_dir(volumes.path().to_path_buf());

    let handle = tokio::spawn(async move { agent.run().await });

    // Query council
    let (resp_tx, resp_rx) = oneshot::channel();
    cmd_tx
        .send(AgentCommand::Council { response: resp_tx })
        .await
        .unwrap();
    let status = resp_rx.await.unwrap();

    assert!(status.leader.is_some());
    assert_eq!(status.leader.unwrap(), "node-1");
    assert_eq!(status.members.len(), 1);
    assert_eq!(status.members[0].name, "node-1");
    assert_eq!(status.app_count, 1);
    assert!(status.term > 0);

    shutdown.cancel();
    council.shutdown().await.ok();
    let _ = handle.await;
}

/// UDP gossip transport sends and receives messages.
#[tokio::test]
async fn udp_gossip_transport_round_trip() {
    use reliaburger::mustard::message::{GossipMessage, GossipPayload};

    let t1 = UdpMustardTransport::bind(addr(0)).await.unwrap();
    let t2 = UdpMustardTransport::bind(addr(0)).await.unwrap();

    let t2_addr = t2.local_addr().unwrap();

    let msg = GossipMessage::new(
        NodeId::new("sender"),
        1,
        GossipPayload::Ping { updates: vec![] },
    );

    t1.send(t2_addr, &msg).await.unwrap();

    // A hang guard on a loopback round trip, which takes milliseconds; a
    // busy host can stretch it (#2955).
    let result = tokio::time::timeout(Duration::from_secs(10), t2.recv()).await;
    assert!(result.is_ok());
    let (_from, received) = result.unwrap().unwrap();
    assert_eq!(received.sender, NodeId::new("sender"));
}

/// TCP reporting transport sends and receives messages.
#[tokio::test]
async fn tcp_reporting_transport_round_trip() {
    use reliaburger::reporting::transport::TcpReportingTransport;
    use reliaburger::reporting::types::{ReportingMessage, ResourceUsage, StateReport};
    use std::time::SystemTime;

    let shutdown = CancellationToken::new();

    let server = TcpReportingTransport::bind(addr(0), shutdown.clone())
        .await
        .unwrap();
    let server_addr = server.local_addr();

    // Client sends to server
    let report = StateReport {
        has_buildah: false,
        node_id: NodeId::new("w1"),
        timestamp: SystemTime::now(),
        running_apps: vec![],
        cached_specs: vec![],
        rollouts: Vec::new(),
        resource_usage: ResourceUsage::default(),
        event_log: vec![],
        job_reservations: Default::default(),
        capacity_refusals: Vec::new(),
    };
    let msg = ReportingMessage::Report(report);

    // The server transport also implements ReportingTransport for sending
    // But for client→server, we call send on any transport pointing at the server
    let client = TcpReportingTransport::bind(addr(0), shutdown.clone())
        .await
        .unwrap();
    client.send(server_addr, &msg).await.unwrap();

    // A hang guard on a loopback round trip (#2955).
    let result = tokio::time::timeout(Duration::from_secs(10), server.recv()).await;
    assert!(result.is_ok());
    let (_, _, received) = result.unwrap().unwrap();
    match received {
        ReportingMessage::Report(r) => assert_eq!(r.node_id, NodeId::new("w1")),
        _ => panic!("expected Report"),
    }

    shutdown.cancel();
}

/// MustardNode publishes membership snapshots via watch channel.
#[tokio::test]
async fn mustard_node_publishes_membership_watch() {
    let net = InMemoryNetwork::new();
    let t1 = net.register(addr(1)).await;
    let _t2 = net.register(addr(2)).await;
    let shutdown = CancellationToken::new();

    let config = GossipConfig::default();
    let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), config.clone(), t1);
    node1.add_seed(NodeId::new("n2"), addr(2));

    let (membership_tx, mut membership_rx) = watch::channel(vec![]);
    node1.set_membership_watch(membership_tx);

    let node_shutdown = shutdown.clone();
    let handle = tokio::spawn(async move { node1.run(node_shutdown).await });

    // A hang guard: the first 500 ms protocol tick publishes it or nothing
    // does (#2955).
    tokio::time::timeout(Duration::from_secs(10), async {
        while !membership_rx
            .borrow()
            .iter()
            .any(|member| member.node_id == NodeId::new("n1"))
        {
            membership_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("membership watch never published the local node");

    let snapshot = membership_rx.borrow().clone();
    // Should have at least node1 itself
    assert!(
        snapshot.iter().any(|m| m.node_id == NodeId::new("n1")),
        "n1 should appear in membership snapshot"
    );

    shutdown.cancel();
    let _ = handle.await;
}

/// CollectSnapshotRequest handler returns instance data.
#[tokio::test]
async fn agent_snapshot_request_returns_instances() {
    let shutdown = CancellationToken::new();

    let (_membership_tx, membership_rx) = watch::channel(vec![]);
    let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
    let (_cmd_tx, cmd_rx) = mpsc::channel(256);

    let cluster = ClusterHandle {
        local_node_id: NodeId::new("node-1"),
        membership_rx,
        raft_metrics_rx: None,
        council: None,
        snapshot_rx,
        report_wake: Default::default(),
        wrapping_ikm: None,
        partition_blocklists: Default::default(),
        crl_handle: Default::default(),
    };

    let grill = ProcessGrill::new();
    let port_allocator = PortAllocator::new(50000, 51000);
    let volumes = tempfile::tempdir().unwrap();
    let mut agent = BunAgent::with_cluster(
        grill,
        port_allocator,
        cmd_rx,
        shutdown.clone(),
        cluster,
        "default".to_string(),
    );
    // Co-located test agents must not touch the shared host firewall.
    agent.set_perimeter_enabled(false);
    agent.set_volumes_dir(volumes.path().to_path_buf());

    let handle = tokio::spawn(async move { agent.run().await });

    // Send a snapshot request
    let (resp_tx, resp_rx) = oneshot::channel();
    snapshot_tx
        .send(CollectSnapshotRequest { response: resp_tx })
        .await
        .unwrap();

    // A hang guard: the snapshot is answered or never is (#2955).
    let snapshot = tokio::time::timeout(Duration::from_secs(10), resp_rx)
        .await
        .unwrap()
        .unwrap();

    // No instances deployed, so empty
    assert!(snapshot.instances.is_empty());
    assert!(snapshot.allocated_ports.is_empty());

    shutdown.cancel();
    let _ = handle.await;
}

/// A delayed catalogue must not restore this worker's already retired endpoint.
#[tokio::test]
async fn worker_without_council_metrics_excludes_its_own_stale_endpoints() {
    use reliaburger::cluster::orchestrate::IngressAssignment;
    use reliaburger::onion::catalog::{CatalogBackend, EndpointCatalog};
    use reliaburger::onion::service_id::ServiceId;

    let shutdown = CancellationToken::new();
    let (_membership_tx, membership_rx) = watch::channel(Vec::new());
    let (_snapshot_tx, snapshot_rx) = mpsc::channel(1);
    let (commands, command_rx) = mpsc::channel(8);
    let cluster = ClusterHandle {
        local_node_id: NodeId::new("worker"),
        membership_rx,
        raft_metrics_rx: None,
        council: None,
        snapshot_rx,
        report_wake: Default::default(),
        wrapping_ikm: None,
        partition_blocklists: Default::default(),
        crl_handle: Default::default(),
    };
    let volumes = tempfile::tempdir().unwrap();
    let mut agent = BunAgent::with_cluster(
        ProcessGrill::new(),
        PortAllocator::new(50000, 51000),
        command_rx,
        shutdown.clone(),
        cluster,
        "default".into(),
    );
    agent.set_perimeter_enabled(false);
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let dns = agent.service_map_watch();
    let routes = agent.routing_table_handle();
    let actor = tokio::spawn(async move { agent.run().await });

    let shared = ServiceId::new("default", "shared");
    let retired = ServiceId::new("default", "retired");
    let local = CatalogBackend {
        execution: None,
        node_id: "worker".into(),
        node_ip: "192.0.2.1".parse().unwrap(),
        host_port: 30001,
        healthy: true,
    };
    let remote = CatalogBackend {
        execution: None,
        node_id: "remote".into(),
        node_ip: "192.0.2.2".parse().unwrap(),
        host_port: 30002,
        healthy: true,
    };
    let catalog = EndpointCatalog::rebuild([
        (shared.clone(), 8080, vec![local.clone(), remote]),
        (retired.clone(), 8080, vec![local]),
    ])
    .unwrap();
    // Hang guards: the query and the actor's exit either happen or never do
    // (#2955).
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let (response, confirmation) = oneshot::channel();
        commands
            .send(AgentCommand::SyncClusterCatalog {
                generation: 1,
                response,
                catalog: Box::new(catalog),
                ingress: vec![IngressAssignment {
                    namespace: "default".into(),
                    name: "shared".into(),
                    config: toml::from_str("host = \"shared.test\"\ntls = \"disabled\"").unwrap(),
                }],
            })
            .await
            .unwrap();
        confirmation.await.unwrap().unwrap();
        let (response, reply) = oneshot::channel();
        commands
            .send(AgentCommand::ResolveAll { response })
            .await
            .unwrap();
        reply.await.unwrap()
    })
    .await;
    // Retire the actor before asserting so a regression cannot leak its tasks.
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(30), actor)
        .await
        .unwrap()
        .unwrap();
    let resolved = result.expect("catalogue query timed out");
    let shared_response = resolved
        .iter()
        .find(|entry| entry.app_name == "shared")
        .unwrap();
    assert_eq!(
        shared_response.total_backends, 1,
        "worker restored its own stale endpoint"
    );
    assert_eq!(shared_response.backends[0].host_port, 30002);
    let retired_response = resolved
        .iter()
        .find(|entry| entry.app_name == "retired")
        .unwrap();
    assert_eq!(retired_response.total_backends, 0);
    let snapshot = dns.borrow();
    assert!(snapshot.resolve(&retired).unwrap().backends.is_empty());
    assert_eq!(snapshot.resolve(&shared).unwrap().backends.len(), 1);
    let table = routes.read().await;
    let route = table.lookup("shared.test", "/").unwrap();
    assert_eq!(route.backends.len(), 1);
    assert_eq!(route.select_backend().unwrap().addr.port(), 30002);
}
