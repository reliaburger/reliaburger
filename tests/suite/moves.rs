//! Cold moves through the public API and the real leader loop, with the
//! runtime's answers mocked (#657).
//!
//! One in-memory council leads. The test plays both nodes: each one's
//! [`MoveGuard`] fences and strips its assignment exactly as the placement
//! reconciler does, and reports what a mocked runtime says it runs. The
//! leader's [`leader_round`] takes the move from phase to phase on those
//! reports. These protect the orchestration; they aren't evidence that a
//! real runtime stops and starts anything (that's `make test-cluster`).

use std::collections::BTreeMap;
use std::sync::Arc;

use reliaburger::bun::agent::InstanceStatus;
use reliaburger::bun::moves::{Watch, leader_round};
use reliaburger::cluster::move_guard::MoveGuard;
use reliaburger::cluster::orchestrate::{NodeAssignment, NodeAssignments};
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use reliaburger::council::node::CouncilNode;
use reliaburger::council::state_machine::CouncilStateMachine;
use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo, CouncilResponse, RaftRequest};
use reliaburger::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};
use reliaburger::moves::{MovePhase, MoveRecord};
use tokio::sync::mpsc;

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
        CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "node-a".to_string()),
    );
    node.initialize(members).await.unwrap();
    let node = Arc::new(node);
    crate::cluster_support::wait_until_leading(&node).await;
    node
}

fn api_router(council: &Arc<CouncilNode>) -> axum::Router {
    let (tx, _rx) = mpsc::channel(8);
    reliaburger::bun::api::router(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(council)),
        None,
        None,
        None,
        None,
        None,
        0,
        None,
    )
}

async fn post(router: &axum::Router, path: &str, body: &str) -> (u16, String) {
    use tower::ServiceExt;
    let request = axum::http::Request::post(path)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// `web`, one replica, placed on node-a.
async fn web_on_node_a(council: &CouncilNode, router: &axum::Router) -> AppId {
    let (status, body) = post(
        router,
        "/v1/apply",
        "[app.web]\nimage = 'web:v1'\nreplicas = 1\n",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let web = AppId::new("web", "default");
    let expected_log_id = council.desired_state().await.last_applied_log;
    let placed = council
        .write(RaftRequest::SchedulingDecisions {
            expected_log_id,
            decisions: vec![SchedulingDecision {
                app_id: web.clone(),
                placements: vec![Placement {
                    node_id: NodeId::new("node-a"),
                    resources: Resources::new(100, 0, 0),
                    ordinal: 0,
                }],
            }],
        })
        .await
        .unwrap();
    assert!(
        !matches!(placed, CouncilResponse::Refused { .. }),
        "{placed:?}"
    );
    web
}

/// What `/v1/placements/{node}` would hand `node` about `web`.
async fn assignment_for(council: &CouncilNode, node: &str) -> NodeAssignments {
    let desired = council.desired_state().await;
    let node_id = NodeId::new(node);
    let web = AppId::new("web", "default");
    let ordinals: Vec<u32> = desired
        .scheduling
        .get(&web)
        .map(|placements| {
            placements
                .iter()
                .filter(|placement| placement.node_id == node_id)
                .map(|placement| placement.ordinal)
                .collect()
        })
        .unwrap_or_default();
    let (epochs, moves) = reliaburger::moves::node_view(&desired, &node_id);
    let mut apps = Vec::new();
    if !ordinals.is_empty() {
        apps.push(NodeAssignment {
            name: "web".into(),
            namespace: "default".into(),
            ordinals,
            spec: desired.apps[&web].clone(),
            held: false,
        });
    }
    NodeAssignments {
        apps,
        epochs,
        moves,
        ..Default::default()
    }
}

/// An instance of `web-0` in the runtime's `state`.
fn instance(state: &str) -> InstanceStatus {
    serde_json::from_value(serde_json::json!({
        "id": "default__web-0",
        "app_name": "web",
        "namespace": "default",
        "state": state,
        "restart_count": 0,
        "host_port": null,
        "pid": null,
    }))
    .unwrap()
}

/// One node's pass: fence and strip as the reconciler does, then report
/// what the mocked runtime runs.
async fn node_pass(
    council: &CouncilNode,
    guard: &mut MoveGuard,
    node: &str,
    statuses: &[InstanceStatus],
) -> NodeAssignments {
    let mut assignments = assignment_for(council, node).await;
    guard.admit(&mut assignments).await.unwrap();
    let reports = guard.reports(node, &assignments, statuses);
    council.move_reports().lock().await.extend(reports);
    assignments
}

async fn the_move(council: &CouncilNode) -> MoveRecord {
    council
        .desired_state()
        .await
        .moves
        .records
        .values()
        .next_back()
        .cloned()
        .unwrap()
}

/// Both nodes, as gossip sees them.
fn alive() -> Vec<NodeId> {
    vec![NodeId::new("node-a"), NodeId::new("node-b")]
}

/// One round of the leader's loop.
async fn round(council: &CouncilNode) {
    leader_round(
        council,
        &alive(),
        &mut Watch::with_down_after(std::time::Duration::ZERO),
    )
    .await;
}

/// Run the leader's loop until the move reaches `phase`, or fail.
async fn leader_until(council: &CouncilNode, phase: MovePhase) {
    for _ in 0..10 {
        if the_move(council).await.phase == phase {
            return;
        }
        round(council).await;
    }
    panic!("the move stopped at {}", the_move(council).await.phase);
}

/// The issue's acceptance case: a restore that runs and then reports an
/// error. The target tried to start the replica, the runtime answered with
/// an error, but the process is up. The move is possibly active from then
/// on: it goes on to `Active`, can't be cancelled, and the source never
/// gets the replica back.
#[tokio::test]
async fn a_start_that_runs_and_then_errors_is_treated_as_possibly_active() {
    let council = single_node_leader().await;
    let router = api_router(&council);
    let web = web_on_node_a(&council, &router).await;
    let mut node_a = MoveGuard::load(None).unwrap();
    let mut node_b = MoveGuard::load(None).unwrap();

    let (status, body) = post(
        &router,
        "/v1/moves",
        r#"{"app":"web","namespace":"default","to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let record: MoveRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(record.phase, MovePhase::Requested);

    // The target holds the incoming replica; the source keeps running it.
    let on_a = node_pass(&council, &mut node_a, "node-a", &[instance("ready")]).await;
    assert_eq!(on_a.apps[0].ordinals, vec![0], "the source still runs it");
    node_pass(&council, &mut node_b, "node-b", &[]).await;
    leader_until(&council, MovePhase::Prepared).await;

    // The source fences, then stops it; only then does it report.
    let on_a = node_pass(&council, &mut node_a, "node-a", &[instance("ready")]).await;
    assert!(on_a.apps.is_empty(), "the fenced replica is left out");
    assert_eq!(node_a.fence().retired_at(&replica(&web)), Some(0));
    round(&council).await;
    assert_eq!(
        the_move(&council).await.phase,
        MovePhase::Prepared,
        "no activation while the source's runtime still lists it"
    );
    node_pass(&council, &mut node_a, "node-a", &[]).await;
    leader_until(&council, MovePhase::ActivationAuthorised).await;
    let desired = council.desired_state().await;
    assert_eq!(desired.scheduling[&web][0].node_id, NodeId::new("node-b"));
    assert_eq!(desired.scheduling[&web][0].ordinal, 0, "the ordinal stays");

    // The target starts it; the runtime errors, but the process is up.
    node_pass(&council, &mut node_b, "node-b", &[instance("starting")]).await;
    leader_until(&council, MovePhase::Active).await;

    // Past the one-way door: no cancel, no way back.
    let (status, body) = post(&router, &format!("/v1/moves/{}/cancel", record.id), "").await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("past activation"), "{body}");
    let on_a = node_pass(&council, &mut node_a, "node-a", &[]).await;
    assert!(on_a.apps.is_empty(), "the source never gets it back");

    // A late assignment from before the move can't start it on the source.
    let mut stale = NodeAssignments {
        apps: vec![NodeAssignment {
            name: "web".into(),
            namespace: "default".into(),
            ordinals: vec![0],
            spec: council.desired_state().await.apps[&web].clone(),
            held: false,
        }],
        ..Default::default()
    };
    node_a.admit(&mut stale).await.unwrap();
    assert!(stale.apps.is_empty(), "the fence covers epoch 0");

    // Healthy on the target: done.
    leader_until(&council, MovePhase::SourceIndependent).await;
    node_pass(&council, &mut node_b, "node-b", &[instance("ready")]).await;
    leader_until(&council, MovePhase::Completed).await;
}

/// Cancelled before activation, the replica stays with its source, which
/// runs it again even if it had already fenced and stopped it.
#[tokio::test]
async fn a_move_cancelled_after_the_source_stopped_hands_the_replica_back() {
    let council = single_node_leader().await;
    let router = api_router(&council);
    let web = web_on_node_a(&council, &router).await;
    let mut node_a = MoveGuard::load(None).unwrap();
    let mut node_b = MoveGuard::load(None).unwrap();
    let (status, body) = post(
        &router,
        "/v1/moves",
        r#"{"app":"web","namespace":"default","replica":0,"to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    node_pass(&council, &mut node_b, "node-b", &[]).await;
    leader_until(&council, MovePhase::Prepared).await;
    let on_a = node_pass(&council, &mut node_a, "node-a", &[instance("ready")]).await;
    assert!(on_a.apps.is_empty());

    let id = the_move(&council).await.id;
    let (status, body) = post(&router, &format!("/v1/moves/{id}/cancel"), "").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(the_move(&council).await.phase, MovePhase::Cancelled);

    let on_a = node_pass(&council, &mut node_a, "node-a", &[]).await;
    assert_eq!(on_a.apps[0].ordinals, vec![0], "the source runs it again");
    assert_eq!(on_a.epochs[0].epoch, 1, "at the epoch the cancel handed it");
    assert_eq!(
        council.desired_state().await.scheduling[&web][0].node_id,
        NodeId::new("node-a")
    );
}

/// A node's reports reach the leader over `POST /v1/moves/report`; on a
/// credential-free development cluster they come without a token, as the
/// reconciler sends them there. A report must name the node that sends it.
#[tokio::test]
async fn a_node_reports_its_moves_to_the_leader() {
    let council = single_node_leader().await;
    let router = api_router(&council);
    web_on_node_a(&council, &router).await;
    let (status, body) = post(
        &router,
        "/v1/moves",
        r#"{"app":"web","namespace":"default","to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let report = r#"{"node":"node-b","reports":[{"report":"prepared","id":1,"node":"node-b"}]}"#;
    let (status, body) = post(&router, "/v1/moves/report", report).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(council.move_reports().lock().await.len(), 1);

    // A report must name its sender...
    let forged = r#"{"node":"node-b","reports":[{"report":"prepared","id":1,"node":"node-c"}]}"#;
    let (status, body) = post(&router, "/v1/moves/report", forged).await;
    assert_eq!(status, 403, "{body}");
    // A report that doesn't fit (from the wrong role, or about a move that
    // doesn't exist) is dropped on its own; the batch's other reports count.
    let mixed = r#"{"node":"node-b","reports":[
        {"report":"fenced","id":1,"epoch":0,"node":"node-b"},
        {"report":"prepared","id":9,"node":"node-b"},
        {"report":"prepared","id":1,"node":"node-b"}]}"#;
    let (status, body) = post(&router, "/v1/moves/report", mixed).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"dropped\":2"), "{body}");
    assert_eq!(council.move_reports().lock().await.len(), 1);
}

/// Drive a move of `web` from node-a to node-b to activation.
async fn activated_move(council: &CouncilNode, router: &axum::Router) -> MoveRecord {
    let mut node_a = MoveGuard::load(None).unwrap();
    let mut node_b = MoveGuard::load(None).unwrap();
    let (status, body) = post(
        router,
        "/v1/moves",
        r#"{"app":"web","namespace":"default","to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    node_pass(council, &mut node_b, "node-b", &[]).await;
    leader_until(council, MovePhase::Prepared).await;
    node_pass(council, &mut node_a, "node-a", &[]).await;
    leader_until(council, MovePhase::ActivationAuthorised).await;
    the_move(council).await
}

/// H2 of the review: a move that needs recovery holds its replica on the
/// target, so `relish move resolve` releases it to ordinary scheduling.
#[tokio::test]
async fn resolving_a_move_that_needs_recovery_releases_its_replica() {
    let council = single_node_leader().await;
    let router = api_router(&council);
    let web = web_on_node_a(&council, &router).await;
    let record = activated_move(&council, &router).await;
    let held = council
        .write(RaftRequest::Move(Box::new(
            reliaburger::moves::MoveChange::RecoveryRequired {
                id: record.id,
                reason: "target silent".into(),
                at_unix_ms: 1,
            },
        )))
        .await
        .unwrap();
    assert!(!matches!(held, CouncilResponse::Refused { .. }), "{held:?}");
    let replica = replica(&web);
    assert!(council.desired_state().await.moves.holds(&replica));

    let (status, body) = post(&router, &format!("/v1/moves/{}/resolve", record.id), "").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(the_move(&council).await.phase, MovePhase::Released);
    assert!(!council.desired_state().await.moves.holds(&replica));
}

/// H2 of the review: a target lost after activation doesn't pin the
/// replica; the leader releases it to ordinary scheduling.
#[tokio::test]
async fn a_target_lost_after_activation_releases_the_replica() {
    let council = single_node_leader().await;
    let router = api_router(&council);
    web_on_node_a(&council, &router).await;
    activated_move(&council, &router).await;
    // Gossip now calls node-b dead. Just called so is a blip: nothing yet.
    leader_round(&council, &[NodeId::new("node-a")], &mut Watch::default()).await;
    assert_eq!(
        the_move(&council).await.phase,
        MovePhase::ActivationAuthorised
    );
    // Dead for long enough.
    leader_round(
        &council,
        &[NodeId::new("node-a")],
        &mut Watch::with_down_after(std::time::Duration::ZERO),
    )
    .await;
    assert_eq!(the_move(&council).await.phase, MovePhase::Released);
}

/// The API names the replica it means, and the council refuses what it
/// can't move.
#[tokio::test]
async fn the_move_api_resolves_the_replica_and_passes_refusals_on() {
    let council = single_node_leader().await;
    let router = api_router(&council);
    web_on_node_a(&council, &router).await;

    let (status, body) = post(
        &router,
        "/v1/moves",
        r#"{"app":"web","namespace":"default","to":"node-a"}"#,
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("already on node-a"), "{body}");

    let (status, body) = post(
        &router,
        "/v1/moves",
        r#"{"app":"web","namespace":"default","replica":3,"to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("no replica 3"), "{body}");

    let (status, body) = post(
        &router,
        "/v1/moves",
        r#"{"app":"ghost","namespace":"default","to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("no replica placed"), "{body}");
}

fn replica(app: &AppId) -> reliaburger::moves::Replica {
    reliaburger::moves::Replica {
        app: app.clone(),
        ordinal: 0,
    }
}
