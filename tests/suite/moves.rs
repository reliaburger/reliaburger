//! Cold moves through the public API and the real leader loop, with the
//! runtime's answers mocked (#657).
//!
//! One in-memory council leads. The test plays both nodes: each one's
//! [`MoveGuard`] fences and strips its assignment exactly as the placement
//! reconciler does, and reports what a mocked runtime says it runs. The
//! leader's [`leader_round`] takes the move from phase to phase on those
//! reports. These protect the orchestration; they aren't evidence that a
//! real runtime stops and starts anything (that's `make test-cluster`).

use reliaburger::moves::serving::VolumeTransferPolicy;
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
    assignment_of(council, node, "web").await
}

/// What `/v1/placements/{node}` would hand `node` about `app`.
async fn assignment_of(council: &CouncilNode, node: &str, app: &str) -> NodeAssignments {
    let desired = council.desired_state().await;
    let node_id = NodeId::new(node);
    let web = AppId::new(app, "default");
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
            name: app.into(),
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

/// A node's API, serving as `node_name`, with an agent that knows only its
/// volumes directory.
async fn node_api(
    council: &Arc<CouncilNode>,
    node_name: &str,
    volumes_dir: std::path::PathBuf,
    policy: Option<VolumeTransferPolicy>,
) -> (
    std::net::SocketAddr,
    mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
) {
    let (tx, mut rx) = mpsc::channel::<reliaburger::bun::agent::AgentCommand>(32);
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            if let reliaburger::bun::agent::AgentCommand::VolumesDir { response } = command {
                let _ = response.send(volumes_dir.clone());
            }
        }
    });
    let router = reliaburger::bun::api::router_with_upgrade(
        tx.clone(),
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
        None,
        0,
        None,
        None,
        None,
        "default".to_string(),
        Some(node_name.to_string()),
        reliaburger::bun::build_runner::BuildSettings::with_timeout(900),
        reliaburger::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        reliaburger::bun::capabilities::StaticCapabilities::default(),
        reliaburger::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        None,
    );
    let router = match policy {
        Some(policy) => router.layer(axum::Extension(policy)),
        None => router,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (address, tx)
}

/// Step 2's end to end, on one host: a volume app's data travels from the
/// source's volumes directory to the target's over the source's API, is
/// switched in at activation, and the source keeps a labelled tombstone.
#[tokio::test]
async fn a_volume_travels_with_its_replica() {
    let council = single_node_leader().await;
    // This cluster has no node certificates: only the development opt-in
    // lets it move a volume (#657 step 2 review, S2-4).
    let insecure = VolumeTransferPolicy {
        allow_insecure: true,
    };
    let refusing = api_router(&council);
    let router = api_router(&council).layer(axum::Extension(insecure));
    let (status, body) = post(
        &router,
        "/v1/apply",
        "[app.db]\nimage = 'db:v1'\nreplicas = 1\n[[app.db.volumes]]\npath = '/data'\n",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let db = AppId::new("db", "default");
    let expected_log_id = council.desired_state().await.last_applied_log;
    council
        .write(RaftRequest::SchedulingDecisions {
            expected_log_id,
            decisions: vec![SchedulingDecision {
                app_id: db.clone(),
                placements: vec![Placement {
                    node_id: NodeId::new("node-a"),
                    resources: Resources::new(100, 0, 0),
                    ordinal: 0,
                }],
            }],
        })
        .await
        .unwrap();

    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let a_live = reliaburger::grill::volume::VolumeManager::new(a_dir.path().to_path_buf())
        .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
        .unwrap();
    std::fs::create_dir_all(a_live.join("pg")).unwrap();
    std::fs::write(a_live.join("pg/PG_VERSION"), b"16\n").unwrap();
    std::fs::write(a_live.join("ledger"), b"write 1\nwrite 2\n").unwrap();
    let (a_address, a_agent) = node_api(
        &council,
        "node-a",
        a_dir.path().to_path_buf(),
        Some(insecure),
    )
    .await;
    let (_b_address, b_agent) = node_api(
        &council,
        "node-b",
        b_dir.path().to_path_buf(),
        Some(insecure),
    )
    .await;

    let (status, body) = post(
        &refusing,
        "/v1/moves",
        r#"{"app":"db","namespace":"default","to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("allow_insecure_volume_transfer"), "{body}");
    assert!(
        council.desired_state().await.moves.records.is_empty(),
        "a refused move never starts"
    );

    let (status, body) = post(
        &router,
        "/v1/moves",
        r#"{"app":"db","namespace":"default","to":"node-b"}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let record: MoveRecord = serde_json::from_str(&body).unwrap();
    assert!(record.carries_volumes);

    // A source without the opt-in serves no volume to a peer it can't
    // identify, whatever the leader decided.
    let (strict_a, _strict_agent) =
        node_api(&council, "node-a", a_dir.path().to_path_buf(), None).await;
    let refused = reqwest::Client::new()
        .get(format!("http://{strict_a}/v1/moves/{}/volumes", record.id))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);
    let body = refused.text().await.unwrap();
    assert!(body.contains("allow_insecure_volume_transfer"), "{body}");

    let mut directory = reliaburger::mustard::directory::NodeDirectory::default();
    directory.endpoints.insert(
        NodeId::new("node-a"),
        reliaburger::mustard::directory::NodeEndpoints {
            api_address: a_address,
            reporting_address: a_address,
        },
    );
    let (_directory_tx, directory_rx) = tokio::sync::watch::channel(directory);
    let http = reliaburger::cluster::ClusterHttp::plaintext();
    let mut node_a = MoveGuard::load(None).unwrap();
    let mut node_b = MoveGuard::load(None).unwrap();
    let pass = async |guard: &mut MoveGuard, node: &str, agent| {
        let mut assignments = assignment_of(&council, node, "db").await;
        let links = reliaburger::cluster::move_guard::VolumeLinks {
            cmd_tx: agent,
            cluster_http: &http,
            service_token: &None,
            directory: &directory_rx,
            node_name: node,
            policy: insecure,
        };
        guard.vet(&links, &assignments).await;
        guard.admit(&mut assignments).await.unwrap();
        guard.carry_volumes(&links, &mut assignments).await;
        let reports = guard.reports(node, &assignments, &[]);
        council.move_reports().lock().await.extend(reports);
        assignments
    };

    pass(&mut node_b, "node-b", &b_agent).await;
    leader_until(&council, MovePhase::Prepared).await;
    pass(&mut node_a, "node-a", &a_agent).await;
    leader_until(&council, MovePhase::SourceFenced).await;
    round(&council).await;
    assert_eq!(
        the_move(&council).await.phase,
        MovePhase::SourceFenced,
        "no activation before the target holds the copy"
    );

    // The target imports in the background; a later pass reports it.
    let imported = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            pass(&mut node_a, "node-a", &a_agent).await;
            pass(&mut node_b, "node-b", &b_agent).await;
            round(&council).await;
            if the_move(&council).await.phase != MovePhase::SourceFenced {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(imported.is_ok(), "the import never finished");
    leader_until(&council, MovePhase::ActivationAuthorised).await;

    // #657 step 2 review, S2-2: the move ends (here released) before the
    // target's next poll. The replica is still the target's, so the target
    // still hears of the move and switches the copy in before starting it.
    let released = council
        .write(RaftRequest::Move(Box::new(
            reliaburger::moves::MoveChange::Resolve {
                id: record.id,
                reason: "released before the target switched".into(),
                at_unix_ms: 1,
            },
        )))
        .await
        .unwrap();
    assert!(
        !matches!(released, CouncilResponse::Refused { .. }),
        "{released:?}"
    );
    assert_eq!(the_move(&council).await.phase, MovePhase::Released);

    let on_b = pass(&mut node_b, "node-b", &b_agent).await;
    assert_eq!(on_b.apps[0].ordinals, vec![0], "the target may start it");
    let b_live = b_dir.path().join("default/db/data");
    assert_eq!(
        std::fs::read(b_live.join("ledger")).unwrap(),
        b"write 1\nwrite 2\n"
    );
    assert_eq!(
        std::fs::read(b_live.join("pg/PG_VERSION")).unwrap(),
        b"16\n"
    );

    pass(&mut node_a, "node-a", &a_agent).await;
    assert!(!a_live.exists(), "the source's copy isn't live any more");
    let tomb = a_dir
        .path()
        .join(format!("default/db/data.move-tombstone-{}-e0", record.id));
    assert_eq!(
        std::fs::read(tomb.join("ledger")).unwrap(),
        b"write 1\nwrite 2\n"
    );
}

/// Two nodes of a development cluster and a volume app `db` on `node-a`,
/// with a cold move of it to `node-b` asked for: what the slow-hash tests
/// start from.
struct VolumeMove {
    council: Arc<CouncilNode>,
    a_dir: tempfile::TempDir,
    b_dir: tempfile::TempDir,
    a_address: std::net::SocketAddr,
    a_agent: mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
    b_agent: mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
    directory: tokio::sync::watch::Receiver<reliaburger::mustard::directory::NodeDirectory>,
    _directory_tx: tokio::sync::watch::Sender<reliaburger::mustard::directory::NodeDirectory>,
    http: reliaburger::cluster::ClusterHttp,
    record: MoveRecord,
}

const INSECURE: VolumeTransferPolicy = VolumeTransferPolicy {
    allow_insecure: true,
};

impl VolumeMove {
    /// `files` are written into the source's `/data` volume first.
    async fn start(files: &[(&str, Vec<u8>)]) -> Self {
        let council = single_node_leader().await;
        let router = api_router(&council).layer(axum::Extension(INSECURE));
        let (status, body) = post(
            &router,
            "/v1/apply",
            "[app.db]\nimage = 'db:v1'\nreplicas = 1\n[[app.db.volumes]]\npath = '/data'\n",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let expected_log_id = council.desired_state().await.last_applied_log;
        council
            .write(RaftRequest::SchedulingDecisions {
                expected_log_id,
                decisions: vec![SchedulingDecision {
                    app_id: AppId::new("db", "default"),
                    placements: vec![Placement {
                        node_id: NodeId::new("node-a"),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }],
            })
            .await
            .unwrap();
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        let a_live = reliaburger::grill::volume::VolumeManager::new(a_dir.path().to_path_buf())
            .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
            .unwrap();
        for (name, contents) in files {
            std::fs::write(a_live.join(name), contents).unwrap();
        }
        let (a_address, a_agent) = node_api(
            &council,
            "node-a",
            a_dir.path().to_path_buf(),
            Some(INSECURE),
        )
        .await;
        let (_b_address, b_agent) = node_api(
            &council,
            "node-b",
            b_dir.path().to_path_buf(),
            Some(INSECURE),
        )
        .await;
        let (status, body) = post(
            &router,
            "/v1/moves",
            r#"{"app":"db","namespace":"default","to":"node-b"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let record: MoveRecord = serde_json::from_str(&body).unwrap();
        let mut directory = reliaburger::mustard::directory::NodeDirectory::default();
        directory.endpoints.insert(
            NodeId::new("node-a"),
            reliaburger::mustard::directory::NodeEndpoints {
                api_address: a_address,
                reporting_address: a_address,
            },
        );
        let (_directory_tx, directory) = tokio::sync::watch::channel(directory);
        Self {
            council,
            a_dir,
            b_dir,
            a_address,
            a_agent,
            b_agent,
            directory,
            _directory_tx,
            http: reliaburger::cluster::ClusterHttp::plaintext(),
            record,
        }
    }

    /// One reconciler pass of `node`, as its placement reconciler runs it;
    /// what it reported to the leader.
    async fn pass(
        &self,
        guard: &mut MoveGuard,
        node: &str,
    ) -> Vec<reliaburger::moves::node::MoveReport> {
        let agent = if node == "node-a" {
            &self.a_agent
        } else {
            &self.b_agent
        };
        let mut assignments = assignment_of(&self.council, node, "db").await;
        let links = reliaburger::cluster::move_guard::VolumeLinks {
            cmd_tx: agent,
            cluster_http: &self.http,
            service_token: &None,
            directory: &self.directory,
            node_name: node,
            policy: INSECURE,
        };
        guard.vet(&links, &assignments).await;
        guard.admit(&mut assignments).await.unwrap();
        guard.carry_volumes(&links, &mut assignments).await;
        let reports = guard.reports(node, &assignments, &[]);
        self.council
            .move_reports()
            .lock()
            .await
            .extend(reports.clone());
        reports
    }

    /// Take the move to `SourceFenced`: the target ready, the source
    /// stopped and fenced.
    async fn fence(&self, node_a: &mut MoveGuard, node_b: &mut MoveGuard) {
        self.pass(node_b, "node-b").await;
        leader_until(&self.council, MovePhase::Prepared).await;
        self.pass(node_a, "node-a").await;
        leader_until(&self.council, MovePhase::SourceFenced).await;
    }
}

/// What `reports` say of the source's hashing: bytes, entries, done.
fn hashing_in(reports: &[reliaburger::moves::node::MoveReport]) -> Option<(u64, u64, bool)> {
    reports.iter().find_map(|report| match report {
        reliaburger::moves::node::MoveReport::Hashing {
            bytes,
            entries,
            done,
            ..
        } => Some((*bytes, *entries, *done)),
        _ => None,
    })
}

/// #3138 review, F1, on a real source and target: the source hashes the
/// whole volume before the target can write a byte. While it does, the
/// source reports how far it is and the target reports no bytes; the
/// source answers "not yet" instead of holding the ask open; the volume is
/// hashed once however often it's asked for; and when the hashing ends the
/// volume travels as it always did. The hash is held with the test gate;
/// how long the leader lets a hash run is tested on its own clock, in
/// `bun::moves`.
#[tokio::test]
async fn a_source_reports_its_hashing_while_the_target_waits() {
    let files = [
        ("ledger", b"write 1\nwrite 2\n".to_vec()),
        ("table", vec![7u8; 300_000]),
    ];
    let total: u64 = files.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    let cluster = VolumeMove::start(&files).await;
    let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let holding = held.clone();
    reliaburger::moves::serving::gate_hashing(
        "node-a",
        Some(Arc::new(move |bytes, _| {
            while bytes > 0 && holding.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })),
    );
    let mut node_a = MoveGuard::load(None).unwrap();
    let mut node_b = MoveGuard::load(None).unwrap();
    cluster.fence(&mut node_a, &mut node_b).await;
    assert_eq!(
        hashing_in(&cluster.pass(&mut node_a, "node-a").await),
        None,
        "nothing is hashed until the target asks"
    );

    // The target asks; the source starts hashing and says how far it is.
    let hashing = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let from_b = cluster.pass(&mut node_b, "node-b").await;
            assert!(
                from_b.iter().any(|report| matches!(
                    report,
                    reliaburger::moves::node::MoveReport::Importing { bytes: 0, .. }
                )),
                "the target has nothing to write yet: {from_b:?}"
            );
            let from_a = cluster.pass(&mut node_a, "node-a").await;
            if let Some(counts) = hashing_in(&from_a).filter(|(bytes, _, _)| *bytes > 0) {
                break counts;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the source never reported its hashing");
    assert!(hashing.0 < total && !hashing.2, "{hashing:?}");
    round(&cluster.council).await;
    assert_eq!(
        the_move(&cluster.council).await.phase,
        MovePhase::SourceFenced
    );
    assert!(
        cluster
            .council
            .move_reports()
            .lock()
            .await
            .iter()
            .any(|report| matches!(
                report,
                reliaburger::moves::node::MoveReport::Hashing { node, .. } if node.0 == "node-a"
            )),
        "the leader keeps the source's count"
    );

    // Another ask while it hashes: "not yet", with the counts, and no
    // second hashing.
    let asked = std::time::Instant::now();
    let not_yet = reqwest::Client::new()
        .get(format!(
            "http://{}/v1/moves/{}/volumes",
            cluster.a_address, cluster.record.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(not_yet.status(), 202);
    assert!(asked.elapsed() < std::time::Duration::from_secs(20));
    let body: serde_json::Value = not_yet.json().await.unwrap();
    assert_eq!(body["hashing"]["bytes"], hashing.0, "{body}");

    held.store(false, std::sync::atomic::Ordering::Relaxed);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            cluster.pass(&mut node_a, "node-a").await;
            cluster.pass(&mut node_b, "node-b").await;
            round(&cluster.council).await;
            if the_move(&cluster.council).await.phase != MovePhase::SourceFenced {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the import never finished");
    assert_eq!(
        reliaburger::moves::serving::hashing("node-a", cluster.record.id),
        Some((total, 2, true)),
        "every byte hashed once, whoever asked"
    );
    leader_until(&cluster.council, MovePhase::ActivationAuthorised).await;
    cluster.pass(&mut node_b, "node-b").await;
    let b_live = cluster.b_dir.path().join("default/db/data");
    assert_eq!(std::fs::read(b_live.join("table")).unwrap(), files[1].1);
    assert_eq!(std::fs::read(b_live.join("ledger")).unwrap(), files[0].1);
    reliaburger::moves::serving::gate_hashing("node-a", None);
}

/// A move cancelled while the source hashes: the source stops reading the
/// volume (the replica runs on it again), and the target stops asking.
#[tokio::test]
async fn a_move_cancelled_while_the_source_hashes_stops_the_hashing() {
    let files = [("table", vec![7u8; 8 << 20])];
    let cluster = VolumeMove::start(&files).await;
    // Slow, not held: about 50 ms for every 64 KiB, so six seconds in all
    // if nothing stops it.
    let read = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let reading = read.clone();
    reliaburger::moves::serving::gate_hashing(
        "node-a",
        Some(Arc::new(move |bytes, _| {
            reading.store(bytes, std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(50));
        })),
    );
    let mut node_a = MoveGuard::load(None).unwrap();
    let mut node_b = MoveGuard::load(None).unwrap();
    cluster.fence(&mut node_a, &mut node_b).await;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            cluster.pass(&mut node_b, "node-b").await;
            let from_a = cluster.pass(&mut node_a, "node-a").await;
            if hashing_in(&from_a).is_some_and(|(bytes, _, _)| bytes > 0) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the source never reported its hashing");

    let cancelled = cluster
        .council
        .write(RaftRequest::Move(Box::new(
            reliaburger::moves::MoveChange::Cancel {
                id: cluster.record.id,
                reason: "cancelled while the source hashed".into(),
                at_unix_ms: 1,
            },
        )))
        .await
        .unwrap();
    assert!(
        !matches!(cancelled, CouncilResponse::Refused { .. }),
        "{cancelled:?}"
    );
    let from_a = cluster.pass(&mut node_a, "node-a").await;
    assert_eq!(hashing_in(&from_a), None);
    assert_eq!(
        reliaburger::moves::serving::hashing("node-a", cluster.record.id),
        None
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let stopped_at = read.load(std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        read.load(std::sync::atomic::Ordering::Relaxed),
        stopped_at,
        "the hashing went on reading after the move was cancelled"
    );
    assert!(stopped_at < 8 << 20, "it had hashed the whole volume");

    // The target hears of the cancel, stops asking and clears up: soon it
    // reports no import at all.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let from_b = cluster.pass(&mut node_b, "node-b").await;
            if from_b.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the target kept its import after the cancel");
    assert!(cluster.a_dir.path().join("default/db/data/table").exists());
    reliaburger::moves::serving::gate_hashing("node-a", None);
}

/// #657 step 2 review round 2 (S2-1, S2-4): a source that can't serve its
/// volume says so before it stops the replica. It never fences, the leader
/// cancels the move, and the replica keeps running where it was. Here the
/// volume has no provisioning record, and in the second half the source
/// hasn't opted in to moving volumes without node certificates.
#[tokio::test]
async fn a_source_that_cant_serve_its_volume_refuses_before_it_stops() {
    for (recorded, source_policy, why) in [
        (false, true, "no provisioning record"),
        (true, false, "allow_insecure_volume_transfer"),
    ] {
        let council = single_node_leader().await;
        let insecure = VolumeTransferPolicy {
            allow_insecure: true,
        };
        let router = api_router(&council).layer(axum::Extension(insecure));
        let (status, body) = post(
            &router,
            "/v1/apply",
            "[app.db]\nimage = 'db:v1'\nreplicas = 1\n[[app.db.volumes]]\npath = '/data'\n",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let db = AppId::new("db", "default");
        let expected_log_id = council.desired_state().await.last_applied_log;
        council
            .write(RaftRequest::SchedulingDecisions {
                expected_log_id,
                decisions: vec![SchedulingDecision {
                    app_id: db.clone(),
                    placements: vec![Placement {
                        node_id: NodeId::new("node-a"),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }],
            })
            .await
            .unwrap();
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        if recorded {
            reliaburger::grill::volume::VolumeManager::new(a_dir.path().to_path_buf())
                .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
                .unwrap();
        } else {
            std::fs::create_dir_all(a_dir.path().join("default/db/data")).unwrap();
        }
        let (_a, a_agent) = node_api(
            &council,
            "node-a",
            a_dir.path().to_path_buf(),
            Some(insecure),
        )
        .await;
        let (_b, b_agent) = node_api(
            &council,
            "node-b",
            b_dir.path().to_path_buf(),
            Some(insecure),
        )
        .await;
        let (status, body) = post(
            &router,
            "/v1/moves",
            r#"{"app":"db","namespace":"default","to":"node-b"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");

        let (_directory_tx, directory_rx) =
            tokio::sync::watch::channel(reliaburger::mustard::directory::NodeDirectory::default());
        let http = reliaburger::cluster::ClusterHttp::plaintext();
        let mut node_a = MoveGuard::load(None).unwrap();
        let mut node_b = MoveGuard::load(None).unwrap();
        let pass = async |guard: &mut MoveGuard, node: &str, agent, allow_insecure| {
            let mut assignments = assignment_of(&council, node, "db").await;
            let links = reliaburger::cluster::move_guard::VolumeLinks {
                cmd_tx: agent,
                cluster_http: &http,
                service_token: &None,
                directory: &directory_rx,
                node_name: node,
                policy: VolumeTransferPolicy { allow_insecure },
            };
            guard.vet(&links, &assignments).await;
            guard.admit(&mut assignments).await.unwrap();
            guard.carry_volumes(&links, &mut assignments).await;
            let reports = guard.reports(node, &assignments, &[]);
            council.move_reports().lock().await.extend(reports);
            assignments
        };

        pass(&mut node_b, "node-b", &b_agent, true).await;
        leader_until(&council, MovePhase::Prepared).await;
        let on_a = pass(&mut node_a, "node-a", &a_agent, source_policy).await;
        assert!(node_a.fence().is_empty(), "a refusing source never fences");
        assert!(
            on_a.apps.iter().any(|app| app.name == "db"),
            "the replica keeps running on the source"
        );
        round(&council).await;
        let record = the_move(&council).await;
        assert_eq!(record.phase, MovePhase::Cancelled, "{why}");
        let reason = record.reason.unwrap_or_default();
        assert!(reason.contains("node-a can't take part"), "{reason}");
        assert!(reason.contains(why), "{reason}");
    }
}
