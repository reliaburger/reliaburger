//! The leader's standby round against a real in-memory council (#2114):
//! what it reads from gossip and the nodes' reports, and what it writes.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use super::standby::{LeaderMemory, leader_round};
use crate::council::log_store::MemLogStore;
use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use crate::council::node::CouncilNode;
use crate::council::state_machine::CouncilStateMachine;
use crate::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};
use crate::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};
use crate::mustard::membership::MembershipSnapshot;
use crate::mustard::state::NodeState;
use crate::reporting::aggregator::AggregatedState;
use crate::reporting::types::{NodeCapabilityReport, ResourceUsage, StateReport};

// Copied from `src/moves/hashing_tests.rs` (#3190).
async fn single_node_leader() -> Arc<CouncilNode> {
    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let node = CouncilNode::new(
        1,
        CouncilConfig {
            heartbeat_interval_ms: 50,
            election_timeout_min_ms: 150,
            election_timeout_max_ms: 400,
            snapshot_threshold: 100,
            max_in_snapshot_log_to_keep: 50,
        },
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    let mut members = BTreeMap::new();
    members.insert(
        1u64,
        CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "leader".to_string()),
    );
    node.initialize(members).await.unwrap();
    let node = Arc::new(node);
    crate::council::wait_until_leading(&node).await;
    node
}

fn member(name: &str) -> MembershipSnapshot {
    MembershipSnapshot {
        node_id: NodeId::new(name),
        address: "127.0.0.1:1".parse().unwrap(),
        state: NodeState::Alive,
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: BTreeMap::new().into(),
        first_seen: Instant::now(),
        resources: None,
    }
}

fn report(name: &str) -> StateReport {
    StateReport {
        has_buildah: false,
        node_id: NodeId::new(name),
        timestamp: SystemTime::now(),
        running_apps: vec![],
        cached_specs: vec![],
        rollouts: Vec::new(),
        resource_usage: ResourceUsage {
            cpu_used_millicores: 0,
            memory_used_mb: 0,
            disk_used_mb: 0,
            gpu_used: 0,
            gpu_total: 0,
            allocated_ports: vec![],
            cpu_total_millicores: 4000,
            memory_total_mb: 8192,
        },
        event_log: vec![],
        job_reservations: Default::default(),
        capacity_refusals: Vec::new(),
    }
}

fn readiness(name: &str) -> crate::reporting::types::NodeReadinessReport {
    crate::reporting::types::NodeReadinessReport {
        node_id: NodeId::new(name),
        evidence: crate::bun::readiness::NodeReadinessEvidence {
            ready: true,
            observed_at_unix_ms: 1,
            subsystems: vec![crate::bun::readiness::SubsystemEvidence {
                name: "agent".to_string(),
                critical: true,
                state: crate::bun::readiness::SubsystemState::Ready,
                state_since_unix_ms: 1,
                last_error: None,
                last_error_unix_ms: None,
                restart_count: 0,
            }],
        },
    }
}

/// Fresh state and readiness reports from `nodes`, and a capability report
/// from each of `capable` saying whether its volumes take cuts.
fn reports(nodes: &[&str], capable: &[(&str, bool)]) -> AggregatedState {
    let mut state = AggregatedState {
        news: 0,
        received_at: Default::default(),
        leadership_epoch: None,
        receive_deadlines: Default::default(),
        reports: HashMap::new(),
        stale_nodes: Default::default(),
        stale_since: Default::default(),
        capability_overdue_since: Default::default(),
        capabilities: HashMap::new(),
        readiness: HashMap::new(),
    };
    for name in nodes {
        state.reports.insert(NodeId::new(*name), report(name));
        state.readiness.insert(NodeId::new(*name), readiness(name));
        state.receive_deadlines.insert(
            NodeId::new(*name),
            tokio::time::Instant::now() + Duration::from_secs(30),
        );
    }
    for (name, snapshots) in capable {
        state.capabilities.insert(
            NodeId::new(*name),
            NodeCapabilityReport {
                node_id: NodeId::new(*name),
                capabilities: crate::meat::cluster_state::NodeCapabilities {
                    containers: true,
                    volume_snapshots: *snapshots,
                    ..Default::default()
                },
                egress_enforcement: Vec::new(),
                egress_degraded: false,
                egress_affected_workloads: Vec::new(),
            },
        );
    }
    state
}

async fn council_with_db_on(home: &str) -> Arc<CouncilNode> {
    let council = single_node_leader().await;
    let spec: crate::config::app::AppSpec = toml::from_str(
        "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
    )
    .unwrap();
    council
        .write(RaftRequest::AppSpec {
            app_id: AppId::new("db", "default"),
            spec: Box::new(spec),
        })
        .await
        .unwrap();
    let expected_log_id = council.desired_state().await.last_applied_log;
    let placed = council
        .write(RaftRequest::SchedulingDecisions {
            expected_log_id,
            decisions: vec![SchedulingDecision {
                app_id: AppId::new("db", "default"),
                placements: vec![Placement {
                    node_id: NodeId::new(home),
                    resources: Resources::new(100, 0, 0),
                    ordinal: 0,
                }],
            }],
        })
        .await
        .unwrap();
    assert!(
        !matches!(
            placed,
            crate::council::types::CouncilResponse::Refused { .. }
        ),
        "{placed:?}"
    );
    council
}

async fn standby_node(council: &CouncilNode) -> Option<NodeId> {
    council
        .desired_state()
        .await
        .standbys
        .get(&AppId::new("db", "default"))
        .and_then(|record| record.node.clone())
}

#[tokio::test]
async fn the_leader_places_a_standby_from_gossip_and_the_nodes_reports() {
    let council = council_with_db_on("a").await;
    let members = vec![member("a"), member("b"), member("c")];
    let mut memory = LeaderMemory::default();
    leader_round(
        &council,
        &members,
        &reports(&["a", "b", "c"], &[("a", true), ("b", false), ("c", true)]),
        &mut memory,
    )
    .await;
    assert_eq!(standby_node(&council).await, Some(NodeId::new("c")));
    let record = council
        .desired_state()
        .await
        .standbys
        .get(&AppId::new("db", "default"))
        .cloned()
        .unwrap();
    assert!(record.fits);
    assert_eq!((record.ordinal, record.epoch), (0, 0));
}

/// Review of #3259: a new leader that has the nodes' state reports but not
/// yet their capability reports leaves the standby where it is.
#[tokio::test]
async fn a_new_leader_without_capability_reports_keeps_the_standby() {
    let council = council_with_db_on("a").await;
    let members = vec![member("a"), member("b"), member("c")];
    let mut memory = LeaderMemory::default();
    leader_round(
        &council,
        &members,
        &reports(&["a", "b", "c"], &[("a", true), ("b", true), ("c", true)]),
        &mut memory,
    )
    .await;
    assert_eq!(standby_node(&council).await, Some(NodeId::new("b")));
    let before = council.desired_state().await.standbys;
    let mut fresh = LeaderMemory::default();
    leader_round(
        &council,
        &members,
        &reports(&["a", "b", "c"], &[]),
        &mut fresh,
    )
    .await;
    assert_eq!(council.desired_state().await.standbys, before);
}

/// #3454: the standby's node came back (or this leader's own Bun just
/// restarted), and the leader has its reports but hasn't heard its labels.
/// That isn't "no longer carries the app's required labels": the standby
/// stays, or a good copy would be dropped for a full send elsewhere.
#[tokio::test]
async fn a_standby_stays_on_a_node_whose_labels_are_unheard() {
    use crate::mustard::membership::MembershipTable;
    use crate::mustard::message::MembershipUpdate;

    let council = council_with_db_on("a").await;
    let app = AppId::new("db", "default");
    let mut spec = council.desired_state().await.apps[&app].clone();
    spec.placement = Some(toml::from_str("required = ['disk=ssd']").unwrap());
    council
        .write(RaftRequest::AppSpec {
            app_id: app,
            spec: Box::new(spec),
        })
        .await
        .unwrap();
    let ssd = BTreeMap::from([("disk".to_string(), "ssd".to_string())]);
    let mut table = MembershipTable::new();
    let hear_of = |table: &mut MembershipTable, name: &str, incarnation| {
        table.apply_update(
            &MembershipUpdate {
                node_id: NodeId::new(name),
                address: "127.0.0.1:1".parse().unwrap(),
                state: NodeState::Alive,
                incarnation,
            },
            Instant::now(),
        );
    };
    for name in ["a", "b", "c"] {
        hear_of(&mut table, name, 1);
        table.set_labels(&NodeId::new(name), &ssd);
    }
    let reports = reports(&["a", "b", "c"], &[("a", true), ("b", true), ("c", true)]);
    let mut memory = LeaderMemory::default();
    leader_round(&council, &table.snapshot(), &reports, &mut memory).await;
    assert_eq!(standby_node(&council).await, Some(NodeId::new("b")));
    let before = council.desired_state().await.standbys;

    table.declare_dead(&NodeId::new("b"));
    table.reap_dead();
    hear_of(&mut table, "b", 2);
    leader_round(&council, &table.snapshot(), &reports, &mut memory).await;
    assert_eq!(council.desired_state().await.standbys, before);

    // Once it says it has no such label, the standby does go elsewhere.
    table.set_labels(&NodeId::new("b"), &BTreeMap::new());
    leader_round(&council, &table.snapshot(), &reports, &mut memory).await;
    assert_eq!(standby_node(&council).await, Some(NodeId::new("c")));
}
