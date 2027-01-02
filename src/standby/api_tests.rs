//! A standby copy through the nodes' real APIs (#2114).
//!
//! One in-memory council leads, and the test plays the home and the standby,
//! each with its own API on a loopback port, as `src/moves/hashing_tests.rs`
//! does for a move. The portable tests check who may take, send and report
//! a cut; the Btrfs one (`make test-linux`) copies a seed and an increment
//! over HTTP into a second filesystem and has the leader record them.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::council::log_store::MemLogStore;
use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use crate::council::node::CouncilNode;
use crate::council::state_machine::CouncilStateMachine;
use crate::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};
use crate::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};
use crate::moves::serving::VolumeTransferPolicy;
use crate::standby::StandbyChange;
use crate::standby::node::StandbyOrder;

// `single_node_leader` and `node_api` are copied from
// `src/moves/hashing_tests.rs` (#3190): unit-test modules don't share
// helpers, so a fix to one goes in both.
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

/// A node's API, serving as `node_name`, with an agent that knows only its
/// volumes directory, and a development cluster's insecure transfer opt-in.
async fn node_api(
    council: &Arc<CouncilNode>,
    node_name: &str,
    volumes_dir: std::path::PathBuf,
) -> std::net::SocketAddr {
    node_api_with(council, node_name, volumes_dir, |router| router).await
}

/// [`node_api`] with more layers on its router.
async fn node_api_with(
    council: &Arc<CouncilNode>,
    node_name: &str,
    volumes_dir: std::path::PathBuf,
    layers: impl FnOnce(axum::Router) -> axum::Router,
) -> std::net::SocketAddr {
    node_api_full(council, node_name, volumes_dir, &[], layers).await
}

/// [`node_api_with`], its leader holding capability reports that say each
/// of `fencing` can stop an app if its workload owner dies (#3284).
async fn node_api_full(
    council: &Arc<CouncilNode>,
    node_name: &str,
    volumes_dir: std::path::PathBuf,
    fencing: &[&str],
    layers: impl FnOnce(axum::Router) -> axum::Router,
) -> std::net::SocketAddr {
    let mut reports = crate::reporting::aggregator::AggregatedState::default();
    for node in fencing {
        reports
            .capabilities
            .insert(NodeId::new(*node), writer_lease_report(node, true));
    }
    node_api_reports(council, node_name, volumes_dir, reports, layers).await
}

/// `node`'s capability report, saying whether it can fence.
fn writer_lease_report(node: &str, fences: bool) -> crate::reporting::types::NodeCapabilityReport {
    crate::reporting::types::NodeCapabilityReport {
        node_id: NodeId::new(node),
        capabilities: crate::meat::cluster_state::NodeCapabilities {
            writer_lease: fences,
            ..Default::default()
        },
        egress_enforcement: Vec::new(),
        egress_degraded: false,
        egress_affected_workloads: Vec::new(),
    }
}

/// A node's API whose aggregator holds `reports`.
async fn node_api_reports(
    council: &Arc<CouncilNode>,
    node_name: &str,
    volumes_dir: std::path::PathBuf,
    reports: crate::reporting::aggregator::AggregatedState,
    layers: impl FnOnce(axum::Router) -> axum::Router,
) -> std::net::SocketAddr {
    let (reports_tx, reports_rx) = tokio::sync::watch::channel(reports);
    // Kept alive for the router's life: a dropped sender ends nothing a
    // test reads, but there's no reason to drop it early.
    std::mem::forget(reports_tx);
    let (tx, mut rx) = mpsc::channel::<crate::bun::agent::AgentCommand>(32);
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            if let crate::bun::agent::AgentCommand::VolumesDir { response } = command {
                let _ = response.send(volumes_dir.clone());
            }
        }
    });
    let router = crate::bun::api::router_with_upgrade(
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
        None,
        0,
        None,
        None,
        Some(reports_rx),
        "default".to_string(),
        Some(node_name.to_string()),
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        crate::bun::capabilities::StaticCapabilities::default(),
        crate::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        None,
    )
    .layer(axum::Extension(VolumeTransferPolicy {
        allow_insecure: true,
    }));
    let router = layers(router);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    address
}

fn db() -> AppId {
    AppId::new("db", "default")
}

/// A council with `db` (one replica on `home`, a managed `/data` and a
/// 5-minute standby) and its standby assigned to `standby`. A test process
/// runs many of these, so each picks its own node names.
async fn council_with_standby(home: &str, standby: &str) -> Arc<CouncilNode> {
    let council = single_node_leader().await;
    let spec: crate::config::app::AppSpec = toml::from_str(
        "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
    )
    .unwrap();
    council
        .write(RaftRequest::AppSpec {
            app_id: db(),
            spec: Box::new(spec),
        })
        .await
        .unwrap();
    let expected_log_id = council.desired_state().await.last_applied_log;
    let placed = council
        .write(RaftRequest::SchedulingDecisions {
            expected_log_id,
            decisions: vec![SchedulingDecision {
                app_id: db(),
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
        .write(RaftRequest::Standby(Box::new(StandbyChange::Assign {
            app: db(),
            home: NodeId::new(home),
            ordinal: 0,
            epoch: 0,
            fits: true,
            base: None,
            node: NodeId::new(standby),
            reason: None,
            at_unix_ms: 1,
        })))
        .await
        .unwrap();
    council
}

/// The orders `node` would get in its placement poll, recorded as its
/// reconciler records them.
async fn record_orders(council: &CouncilNode, node: &str) -> Vec<StandbyOrder> {
    let desired = council.desired_state().await;
    let orders = crate::standby::node::node_view(&desired, &NodeId::new(node));
    crate::standby::node::record(node, &orders);
    orders
}

async fn post_json(url: String, body: serde_json::Value) -> (u16, String) {
    let response = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

#[tokio::test]
async fn only_the_home_serves_a_cut_and_only_for_the_current_generation() {
    let council = council_with_standby("api-home-1", "api-standby-1").await;
    let home_dir = tempfile::tempdir().unwrap();
    let standby_dir = tempfile::tempdir().unwrap();
    let home = node_api(&council, "api-home-1", home_dir.path().to_path_buf()).await;
    let standby = node_api(&council, "api-standby-1", standby_dir.path().to_path_buf()).await;
    record_orders(&council, "api-home-1").await;
    record_orders(&council, "api-standby-1").await;
    let cut = |address: std::net::SocketAddr, generation: u64| {
        post_json(
            format!("http://{address}/v1/standby/cut"),
            serde_json::json!({
                "app": { "name": "db", "namespace": "default" },
                "generation": generation,
            }),
        )
    };

    // The standby isn't the home: it serves nothing.
    let (status, body) = cut(standby, 1).await;
    assert_eq!(status, 404, "{body}");
    assert!(body.contains("isn't the home"), "{body}");

    // A cut for a generation the home wasn't handed.
    let (status, body) = cut(home, 2).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("generation 1"), "{body}");

    // The right generation, but the volume isn't a Btrfs subvolume here
    // (no volume at all on this test's plain directory): refused, by name.
    let (status, body) = cut(home, 1).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("/data"), "{body}");

    // A stream of a cut that isn't of the current generation, or of a
    // volume the app hasn't.
    let get = |query: &str| {
        let url = format!("http://{home}/v1/standby/stream?namespace=default&app=db&{query}");
        async move {
            let response = reqwest::get(url).await.unwrap();
            (response.status().as_u16(), response.text().await.unwrap())
        }
    };
    let (status, body) = get("cut=g2-1&volume=/data").await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = get("cut=g1-1&volume=/etc").await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = get("cut=g1-1&volume=/data").await;
    assert_eq!(status, 404, "{body}");
    // A missing parent is told apart from a missing cut, so the standby
    // knows a full send will do (review of #3268).
    std::fs::create_dir_all(
        crate::standby::copy::HomeCuts::new(home_dir.path())
            .path("default", "db", "/data", "g1-1")
            .unwrap(),
    )
    .unwrap();
    let response = reqwest::get(format!(
        "http://{home}/v1/standby/stream?namespace=default&app=db&cut=g1-1&volume=/data&parent=g1-9"
    ))
    .await
    .unwrap();
    assert_eq!(response.status().as_u16(), 404);
    assert_eq!(
        response
            .headers()
            .get(crate::standby::worker::MISSING_HEADER)
            .map(|value| value.to_str().unwrap()),
        Some("parent")
    );
    let (status, body) = get("volume=/data").await;
    assert_eq!(status, 400, "{body}");
    let response = reqwest::get(format!(
        "http://{home}/v1/standby/stream?cut=g1-1&volume=/data"
    ))
    .await
    .unwrap();
    assert_eq!(response.status().as_u16(), 400);
}

#[tokio::test]
async fn the_leader_records_a_cut_only_from_the_standby_at_its_generation() {
    let council = council_with_standby("api-home-2", "api-standby-2").await;
    let dir = tempfile::tempdir().unwrap();
    let leader = node_api(&council, "api-leader-2", dir.path().to_path_buf()).await;
    let report = |node: &str, generation: u64, sequence: u64| {
        post_json(
            format!("http://{leader}/v1/standby/report"),
            serde_json::json!({
                "node": node,
                "app": { "name": "db", "namespace": "default" },
                "generation": generation,
                "cut": {
                    "name": format!("g{generation}-{sequence}"),
                    "sequence": sequence,
                    "taken_at_unix_ms": 1_000,
                    "recorded_at_unix_ms": 0,
                    "epoch": 0,
                    "bytes": 42,
                    "volume_ids": { "/data": "v1" },
                },
            }),
        )
    };
    let (status, body) = report("api-other-2", 1, 2).await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = report("api-standby-2", 2, 2).await;
    assert_eq!(status, 409, "{body}");
    assert!(
        council
            .desired_state()
            .await
            .standbys
            .get(&db())
            .unwrap()
            .last_cut
            .is_none()
    );

    let (status, body) = report("api-standby-2", 1, 2).await;
    assert_eq!(status, 200, "{body}");
    let record = council
        .desired_state()
        .await
        .standbys
        .get(&db())
        .cloned()
        .unwrap();
    assert_eq!(record.phase, crate::standby::StandbyPhase::Current);
    let cut = record.last_cut.unwrap();
    assert_eq!((cut.name.as_str(), cut.bytes), ("g1-2", 42));
    // An earlier cut, reported late, changes nothing.
    let (status, body) = report("api-standby-2", 1, 1).await;
    assert_eq!(status, 409, "{body}");
}

/// Record cut `g1-{sequence}` of `standby`'s generation 1 in the council.
async fn record_cut(council: &CouncilNode, standby: &str, sequence: u64, taken_at: u64) {
    let written = council
        .write(RaftRequest::Standby(Box::new(StandbyChange::Cut {
            app: db(),
            generation: 1,
            node: NodeId::new(standby),
            cut: crate::standby::StandbyCut {
                name: format!("g1-{sequence}"),
                sequence,
                taken_at_unix_ms: taken_at,
                recorded_at_unix_ms: 0,
                epoch: 0,
                bytes: 42,
                volume_ids: Default::default(),
            },
            at_unix_ms: taken_at + 100,
        })))
        .await
        .unwrap();
    assert!(
        !matches!(
            written,
            crate::council::types::CouncilResponse::Refused { .. }
        ),
        "{written:?}"
    );
}

/// #2114, by hand: `relish volumes failover` needs the operator's word, a
/// standby holding a whole cut, and the right node; then one entry moves
/// the app, and the old home's next renewal is refused as failed over.
#[tokio::test]
async fn a_failover_by_hand_needs_the_operators_word_and_a_whole_cut() {
    use crate::mustard::state::NodeState;
    let council = council_with_standby("fo-home-1", "fo-standby-1").await;
    let dir = tempfile::tempdir().unwrap();
    let roster = roster(&[
        ("fo-home-1", NodeState::Dead),
        ("fo-standby-1", NodeState::Alive),
    ])
    .await;
    let leader = node_api_full(
        &council,
        "fo-leader-1",
        dir.path().to_path_buf(),
        &["fo-standby-1"],
        |router| {
            router
                .layer(axum::Extension(roster))
                .layer(axum::Extension(quick()))
        },
    )
    .await;
    let failover =
        |body: serde_json::Value| post_json(format!("http://{leader}/v1/volumes/failover"), body);
    let (status, body) = failover(serde_json::json!({
        "app": "db", "namespace": "default"
    }))
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("--yes"), "{body}");
    // Still seeding: nothing to start from.
    let (status, body) = failover(serde_json::json!({
        "app": "db", "namespace": "default", "yes": true
    }))
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("still seeding"), "{body}");

    record_cut(&council, "fo-standby-1", 2, 1_000).await;
    // The writer lease's wait still holds, counted from this leader's
    // takeover: quick() makes it 200 ms.
    council
        .writer_contacts()
        .lock()
        .await
        .observe_term(council.current_term(), std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let (status, body) = failover(serde_json::json!({
        "app": "db", "namespace": "default", "to": "fo-other-1", "yes": true
    }))
    .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("fo-standby-1"), "{body}");

    let (status, body) = failover(serde_json::json!({
        "app": "db", "namespace": "default", "yes": true
    }))
    .await;
    assert_eq!(status, 200, "{body}");
    let record: crate::moves::MoveRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(record.mode, crate::moves::MoveMode::Failover);
    assert_eq!(record.target, NodeId::new("fo-standby-1"));
    let facts = record.failover.unwrap();
    assert_eq!(facts.cut.name, "g1-2");
    assert!(!facts.automatic);

    let desired = council.desired_state().await;
    let replica = crate::moves::Replica {
        app: db(),
        ordinal: 0,
    };
    assert_eq!(desired.moves.epoch(&replica), 1);
    assert_eq!(
        desired.scheduling.get(&db()).unwrap()[0].node_id,
        NodeId::new("fo-standby-1")
    );
    let standby = desired.standbys.get(&db()).unwrap();
    assert_eq!(standby.node, Some(NodeId::new("fo-home-1")));
    assert_eq!(standby.base.as_ref().unwrap().name, "g1-2");
    // The failover ended: the contacts lock nothing for it any more, and
    // the old home's renewal is refused, which kills its copy.
    let contacts = council.writer_contacts().lock().await;
    assert!(!contacts.failing_over(&replica));
    drop(contacts);
    assert!(council.pending_failovers().lock().await.is_empty());
    let view = crate::moves::writer_lease::placement_view(&desired, &replica);
    assert!(
        crate::moves::writer_lease::grant_decision(&view, &NodeId::new("fo-home-1"), 0)
            .unwrap_err()
            .revokes()
    );
    // Again: nothing left to fail over from.
    let (status, body) = failover(serde_json::json!({
        "app": "db", "namespace": "default", "yes": true
    }))
    .await;
    assert_eq!(status, 409, "{body}");
}

fn member(
    name: &str,
    state: crate::mustard::state::NodeState,
) -> crate::mustard::membership::MembershipSnapshot {
    crate::mustard::membership::MembershipSnapshot {
        node_id: NodeId::new(name),
        address: "127.0.0.1:1".parse().unwrap(),
        state,
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: std::collections::BTreeMap::new().into(),
        first_seen: std::time::Instant::now(),
        resources: None,
    }
}

/// #2114: the leader fails an app over by itself only once its home is
/// dead and silent for the waits, its standby alive with a whole cut; and
/// not one whose app says `failover = "manual"`.
#[tokio::test]
async fn the_leader_fails_over_a_dead_silent_home_onto_a_live_standby() {
    use crate::mustard::state::NodeState;
    let council = council_with_standby("lr-home-1", "lr-standby-1").await;
    record_cut(&council, "lr-standby-1", 3, now_ms()).await;
    let quick = crate::moves::writer_lease::FailoverTimings {
        failover_after: std::time::Duration::ZERO,
        lease: std::time::Duration::from_millis(100),
        margin: std::time::Duration::from_millis(100),
    };
    let mut watch = crate::bun::failover::HomeWatch::default();
    let replica = crate::moves::Replica {
        app: db(),
        ordinal: 0,
    };
    // Alive: nothing happens, however silent.
    let alive = [
        member("lr-home-1", NodeState::Alive),
        member("lr-standby-1", NodeState::Alive),
    ];
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    crate::bun::failover::leader_round(&council, &alive, &fences(), &quick, &mut watch).await;
    assert_eq!(council.desired_state().await.moves.epoch(&replica), 0);
    // Dead, but the standby is dead too.
    let both_dead = [
        member("lr-home-1", NodeState::Dead),
        member("lr-standby-1", NodeState::Dead),
    ];
    crate::bun::failover::leader_round(&council, &both_dead, &fences(), &quick, &mut watch).await;
    assert_eq!(council.desired_state().await.moves.epoch(&replica), 0);
    // Dead, but it renewed just now.
    council
        .writer_contacts()
        .lock()
        .await
        .record(&replica, std::time::Instant::now());
    let home_dead = [
        member("lr-home-1", NodeState::Dead),
        member("lr-standby-1", NodeState::Alive),
    ];
    crate::bun::failover::leader_round(&council, &home_dead, &fences(), &quick, &mut watch).await;
    assert_eq!(council.desired_state().await.moves.epoch(&replica), 0);
    // Silent for the waits: it fails over.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    crate::bun::failover::leader_round(&council, &home_dead, &fences(), &quick, &mut watch).await;
    let desired = council.desired_state().await;
    assert_eq!(desired.moves.epoch(&replica), 1);
    let record = desired.moves.latest_for(&replica).unwrap();
    let facts = record.failover.as_ref().unwrap();
    assert!(facts.automatic);
    assert_eq!(facts.cut.name, "g1-3");
    assert!(facts.home_dead_for_ms.is_some());
    assert_eq!(record.requested_by, "leader");
}

#[tokio::test]
async fn the_leader_leaves_a_manual_app_to_its_operator() {
    use crate::mustard::state::NodeState;
    let council = council_with_standby("lr-home-2", "lr-standby-2").await;
    let spec: crate::config::app::AppSpec = toml::from_str(
        "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n\
         failover = 'manual'\n",
    )
    .unwrap();
    council
        .write(RaftRequest::AppSpec {
            app_id: db(),
            spec: Box::new(spec),
        })
        .await
        .unwrap();
    record_cut(&council, "lr-standby-2", 3, now_ms()).await;
    let quick = crate::moves::writer_lease::FailoverTimings {
        failover_after: std::time::Duration::ZERO,
        lease: std::time::Duration::ZERO,
        margin: std::time::Duration::ZERO,
    };
    let home_dead = [
        member("lr-home-2", NodeState::Dead),
        member("lr-standby-2", NodeState::Alive),
    ];
    let mut watch = crate::bun::failover::HomeWatch::default();
    crate::bun::failover::leader_round(&council, &home_dead, &fences(), &quick, &mut watch).await;
    let replica = crate::moves::Replica {
        app: db(),
        ordinal: 0,
    };
    assert_eq!(council.desired_state().await.moves.epoch(&replica), 0);
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// The standby nodes the tests use, each reporting that it can stop an app
/// whose workload owner dies (#3291).
fn fences() -> crate::standby::failover::FencingMap {
    [
        "lr-standby-1",
        "lr-standby-2",
        "lr-standby-3",
        "lr-standby-4",
    ]
    .into_iter()
    .map(|node| {
        (
            NodeId::new(node),
            crate::standby::failover::TargetFencing::Fences,
        )
    })
    .collect()
}

fn quick() -> crate::moves::writer_lease::FailoverTimings {
    crate::moves::writer_lease::FailoverTimings {
        failover_after: std::time::Duration::ZERO,
        lease: std::time::Duration::from_millis(100),
        margin: std::time::Duration::from_millis(100),
    }
}

/// A council whose app `db` on `home` has a standby on `standby` holding a
/// cut taken `age_ms` ago, the home dead in gossip and silent past the
/// quick waits: one leader round, and whether it failed over.
async fn round_after_silence(
    home: &str,
    standby: &str,
    age_ms: u64,
    fences: crate::standby::failover::FencingMap,
    before: impl AsyncFnOnce(&CouncilNode),
) -> bool {
    use crate::mustard::state::NodeState;
    let council = council_with_standby(home, standby).await;
    record_cut(&council, standby, 3, now_ms() - age_ms).await;
    before(&council).await;
    let mut watch = crate::bun::failover::HomeWatch::default();
    let home_dead = [
        member(home, NodeState::Dead),
        member(standby, NodeState::Alive),
    ];
    crate::bun::failover::leader_round(&council, &home_dead, &fences, &quick(), &mut watch).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    crate::bun::failover::leader_round(&council, &home_dead, &fences, &quick(), &mut watch).await;
    let replica = crate::moves::Replica {
        app: db(),
        ordinal: 0,
    };
    council.desired_state().await.moves.epoch(&replica) == 1
}

/// Review of #3292, item 2: a copy a week old when the home went silent is
/// never the leader's to fail over onto; a fresh one is.
#[tokio::test]
async fn the_leader_leaves_a_week_old_copy_to_its_operator() {
    let week = 7 * 24 * 3600 * 1000;
    assert!(!round_after_silence("lr-home-3", "lr-standby-3", week, fences(), async |_| {}).await);
    assert!(round_after_silence("lr-home-4", "lr-standby-4", 1_000, fences(), async |_| {}).await);
}

/// Review of #3292, item 4: a home someone cordoned is planned downtime,
/// and waits.
#[tokio::test]
async fn the_leader_leaves_a_cordoned_home_alone() {
    let cordoned = round_after_silence(
        "lr-home-5",
        "lr-standby-4",
        1_000,
        fences(),
        async |council| {
            let written = council
                .write(RaftRequest::Cordon {
                    node_id: "lr-home-5".into(),
                    reason: crate::cluster::cordon::CordonReason::Operator,
                    set_by: "operator".into(),
                    set_at_unix_ms: 1,
                })
                .await
                .unwrap();
            assert!(
                !matches!(
                    written,
                    crate::council::types::CouncilResponse::Refused { .. }
                ),
                "{written:?}"
            );
        },
    )
    .await;
    assert!(!cordoned);
}

/// #3291: never onto a node that hasn't said it can stop the app if its
/// workload owner dies.
#[tokio::test]
async fn the_leader_never_fails_over_onto_a_node_that_cannot_fence() {
    let none = std::collections::HashMap::new();
    assert!(!round_after_silence("lr-home-6", "lr-standby-4", 1_000, none, async |_| {}).await);
    let refuses: crate::standby::failover::FencingMap = [(
        NodeId::new("lr-standby-4"),
        crate::standby::failover::TargetFencing::CannotFence,
    )]
    .into();
    assert!(!round_after_silence("lr-home-7", "lr-standby-4", 1_000, refuses, async |_| {}).await);
}

/// #3363: a leader that has just taken over hasn't heard the standby's
/// capabilities yet. It waits for them, says so without advising a
/// failover by hand, and fails over by itself once the report arrives.
#[tokio::test]
async fn a_fresh_leader_waits_for_the_standbys_report_and_never_advises_a_failover_by_hand() {
    use crate::mustard::state::NodeState;
    let (home, standby) = ("lr-home-8", "lr-standby-8");
    let council = council_with_standby(home, standby).await;
    record_cut(&council, standby, 3, now_ms() - 1_000).await;
    // A fresh leader: nothing noted, nothing heard.
    let mut watch = crate::bun::failover::HomeWatch::default();
    let home_dead = [
        member(home, NodeState::Dead),
        member(standby, NodeState::Alive),
    ];
    let unheard = std::collections::HashMap::new();
    for _ in 0..2 {
        crate::bun::failover::leader_round(&council, &home_dead, &unheard, &quick(), &mut watch)
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    let replica = crate::moves::Replica {
        app: db(),
        ordinal: 0,
    };
    assert_eq!(council.desired_state().await.moves.epoch(&replica), 0);
    let said = watch.noted(&db().to_string()).unwrap().to_string();
    assert!(said.contains("hasn't reported yet"), "{said}");
    assert!(!said.contains("relish volumes failover"), "{said}");
    // The report arrives: the next round fails over by itself.
    let heard: crate::standby::failover::FencingMap = [(
        NodeId::new(standby),
        crate::standby::failover::TargetFencing::Fences,
    )]
    .into();
    crate::bun::failover::leader_round(&council, &home_dead, &heard, &quick(), &mut watch).await;
    assert_eq!(council.desired_state().await.moves.epoch(&replica), 1);
}

/// Gossip's roster as a node's API holds it.
async fn roster(
    members: &[(&str, crate::mustard::state::NodeState)],
) -> crate::bun::api::KnownMembers {
    let known = crate::bun::api::KnownMembers::default();
    let roster = members
        .iter()
        .map(|(name, state)| crate::bun::api::RosterMember {
            info: crate::bun::api::NodeMembershipInfo {
                node_id: NodeId::new(*name),
                address: "127.0.0.1:1".parse().unwrap(),
                api_advertised: true,
                jobs: None,
                ingress: None,
            },
            gossip_address: "127.0.0.1:2".parse().unwrap(),
            state: *state,
            incarnation: 1,
            labels: crate::meat::NodeLabels::Heard(Default::default()),
        })
        .collect();
    known
        .refresh(roster, &Default::default(), std::time::Instant::now())
        .await;
    known
}

/// Review of #3292, item 1 and M1: `--yes` skips only gossip's two
/// minutes. The failover by hand waits out the old home's writer lease and
/// its margin, says how long is left, and is refused unless this node's
/// roster has the home dead or gone and the standby alive.
#[tokio::test]
async fn a_failover_by_hand_waits_out_the_lease_and_needs_the_home_dead() {
    use crate::mustard::state::NodeState;
    let council = council_with_standby("fo-home-2", "fo-standby-2").await;
    record_cut(&council, "fo-standby-2", 2, now_ms()).await;
    let dir = tempfile::tempdir().unwrap();
    let ask = |leader: std::net::SocketAddr| {
        post_json(
            format!("http://{leader}/v1/volumes/failover"),
            serde_json::json!({"app": "db", "namespace": "default", "yes": true}),
        )
    };
    // No roster: refused.
    let bare = node_api(&council, "fo-leader-2", dir.path().to_path_buf()).await;
    let (status, body) = ask(bare).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("roster"), "{body}");
    // The home only suspect, or the standby not alive: refused.
    for (home, standby, words) in [
        (NodeState::Suspect, NodeState::Alive, "suspect"),
        (NodeState::Alive, NodeState::Alive, "alive"),
        (NodeState::Dead, NodeState::Suspect, "fo-standby-2"),
    ] {
        let roster = roster(&[("fo-home-2", home), ("fo-standby-2", standby)]).await;
        let leader = node_api_with(
            &council,
            "fo-leader-2",
            dir.path().to_path_buf(),
            |router| router.layer(axum::Extension(roster)),
        )
        .await;
        let (status, body) = ask(leader).await;
        assert_eq!(status, 409, "{body}");
        assert!(body.contains(words), "{words}: {body}");
    }
    // The home dead, inside the lease's window: refused, with the seconds
    // left; after it, admitted.
    let timings = crate::moves::writer_lease::FailoverTimings {
        failover_after: std::time::Duration::from_secs(600),
        lease: std::time::Duration::from_secs(2),
        margin: std::time::Duration::from_secs(1),
    };
    let roster = roster(&[
        ("fo-home-2", NodeState::Dead),
        ("fo-standby-2", NodeState::Alive),
    ])
    .await;
    // A standby that hasn't reported whether it can fence: refused, as a
    // wait (re-check of #3292, #3363).
    let unfenced = node_api_with(&council, "fo-leader-2", dir.path().to_path_buf(), {
        let roster = roster.clone();
        move |router| {
            router
                .layer(axum::Extension(roster))
                .layer(axum::Extension(timings))
        }
    })
    .await;
    let (status, body) = ask(unfenced).await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body.contains("hasn't reported to this leader yet"),
        "{body}"
    );
    let leader = node_api_full(
        &council,
        "fo-leader-2",
        dir.path().to_path_buf(),
        &["fo-standby-2"],
        |router| {
            router
                .layer(axum::Extension(roster))
                .layer(axum::Extension(timings))
        },
    )
    .await;
    council.writer_contacts().lock().await.record(
        &crate::moves::Replica {
            app: db(),
            ordinal: 0,
        },
        std::time::Instant::now(),
    );
    let (status, body) = ask(leader).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("s more"), "{body}");
    tokio::time::sleep(std::time::Duration::from_millis(3_200)).await;
    let (status, body) = ask(leader).await;
    assert_eq!(status, 200, "{body}");
}

/// Review of #3363: by hand, a standby that says it can't fence is refused
/// as one that can't, and one whose reports are overdue is refused with
/// what to check, never with "try again shortly".
#[tokio::test]
async fn a_failover_by_hand_onto_a_node_that_cant_fence_or_is_silent_is_refused() {
    use crate::mustard::state::NodeState;
    let council = council_with_standby("fo-home-5", "fo-standby-5").await;
    record_cut(&council, "fo-standby-5", 2, now_ms()).await;
    let dir = tempfile::tempdir().unwrap();
    let roster = roster(&[
        ("fo-home-5", NodeState::Dead),
        ("fo-standby-5", NodeState::Alive),
    ])
    .await;
    let mut cannot = crate::reporting::aggregator::AggregatedState::default();
    cannot.capabilities.insert(
        NodeId::new("fo-standby-5"),
        writer_lease_report("fo-standby-5", false),
    );
    let mut silent = crate::reporting::aggregator::AggregatedState::default();
    silent.capability_overdue_since.insert(
        NodeId::new("fo-standby-5"),
        tokio::time::Instant::now() - std::time::Duration::from_secs(90),
    );
    for (reports, words) in [
        (cannot, "fo-standby-5 can't stop the app"),
        (
            silent,
            "fo-standby-5 hasn't sent the leader its capability report",
        ),
    ] {
        let leader = node_api_reports(
            &council,
            "fo-leader-5",
            dir.path().to_path_buf(),
            reports,
            {
                let roster = roster.clone();
                move |router| router.layer(axum::Extension(roster))
            },
        )
        .await;
        let (status, body) = post_json(
            format!("http://{leader}/v1/volumes/failover"),
            serde_json::json!({"app": "db", "namespace": "default", "yes": true}),
        )
        .await;
        assert_eq!(status, 409, "{body}");
        assert!(body.contains(words), "{words}: {body}");
        assert!(!body.contains("try again shortly"), "{body}");
    }
}

/// Re-check of #3292, M1: gossip forgets a dead member after a minute, so a
/// leader started later has never heard of the home. By hand, that's no
/// refusal: the leader counts the lease from its own takeover, and admits
/// the failover once that has passed. A home the roster has alive is still
/// refused.
#[tokio::test]
async fn a_failover_by_hand_of_a_home_gossip_forgot_waits_out_the_lease() {
    use crate::mustard::state::NodeState;
    let council = council_with_standby("fo-home-3", "fo-standby-3").await;
    record_cut(&council, "fo-standby-3", 2, now_ms()).await;
    let dir = tempfile::tempdir().unwrap();
    let ask = |leader: std::net::SocketAddr| {
        post_json(
            format!("http://{leader}/v1/volumes/failover"),
            serde_json::json!({"app": "db", "namespace": "default", "yes": true}),
        )
    };
    let timings = crate::moves::writer_lease::FailoverTimings {
        failover_after: std::time::Duration::from_secs(600),
        lease: std::time::Duration::from_secs(2),
        margin: std::time::Duration::from_secs(1),
    };
    let alive = roster(&[
        ("fo-home-3", NodeState::Alive),
        ("fo-standby-3", NodeState::Alive),
    ])
    .await;
    let leader = node_api_full(
        &council,
        "fo-leader-3",
        dir.path().to_path_buf(),
        &["fo-standby-3"],
        |router| {
            router
                .layer(axum::Extension(alive))
                .layer(axum::Extension(timings))
        },
    )
    .await;
    let (status, body) = ask(leader).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("alive"), "{body}");

    let forgot = roster(&[("fo-standby-3", NodeState::Alive)]).await;
    let leader = node_api_full(
        &council,
        "fo-leader-3",
        dir.path().to_path_buf(),
        &["fo-standby-3"],
        |router| {
            router
                .layer(axum::Extension(forgot))
                .layer(axum::Extension(timings))
        },
    )
    .await;
    // This leader takes over now, and has heard nothing from the home.
    council
        .writer_contacts()
        .lock()
        .await
        .observe_term(council.current_term(), std::time::Instant::now());
    let (status, body) = ask(leader).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("s more"), "{body}");
    tokio::time::sleep(std::time::Duration::from_millis(3_200)).await;
    let (status, body) = ask(leader).await;
    assert_eq!(status, 200, "{body}");
}

/// Review of #3292, M2: a home whose failed-over volume isn't live yet
/// takes no cut: whatever is at the live path isn't the app's volume.
#[tokio::test]
async fn a_home_takes_no_cut_while_its_volume_is_not_live() {
    let council = council_with_standby("nl-home-1", "nl-standby-1").await;
    let dir = tempfile::tempdir().unwrap();
    let home = node_api(&council, "nl-home-1", dir.path().to_path_buf()).await;
    record_orders(&council, "nl-home-1").await;
    crate::moves::serving::record_not_live(
        "nl-home-1",
        std::collections::BTreeSet::from([("default".to_string(), "db".to_string())]),
    );
    let (status, body) = post_json(
        format!("http://{home}/v1/standby/cut"),
        serde_json::json!({
            "app": { "name": "db", "namespace": "default" },
            "generation": 1,
        }),
    )
    .await;
    crate::moves::serving::record_not_live("nl-home-1", Default::default());
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("isn't live"), "{body}");
}

/// #2114 done-when, on real Btrfs, through the nodes' real APIs: the
/// standby asks the home for a cut, receives the seed and then an
/// increment against the cut the leader recorded, and the leader records
/// each; the received copy reads back as the home's volume did.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
async fn btrfs_standby_copies_a_seed_and_an_increment_over_the_api() {
    let home_fs = crate::standby::copy::tests::BtrfsMount::new();
    let standby_fs = crate::standby::copy::tests::BtrfsMount::new();
    let live = crate::grill::volume::VolumeManager::new(&home_fs.mount)
        .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
        .unwrap();
    std::fs::write(live.join("wal"), b"v1").unwrap();
    let council = council_with_standby("e2e-home", "e2e-standby").await;
    let home = node_api(&council, "e2e-home", home_fs.mount.clone()).await;
    let leader = node_api(&council, "e2e-leader", home_fs.mount.clone()).await;
    let base = format!("http://{home}");
    for (round, content) in [(1u64, b"v1"), (2, b"v2")] {
        if round == 2 {
            std::fs::write(live.join("wal"), content).unwrap();
        }
        record_orders(&council, "e2e-home").await;
        let order = record_orders(&council, "e2e-standby").await.remove(0);
        let receipt = crate::standby::worker::copy_cut(
            reqwest::Client::new(),
            None,
            base.clone(),
            standby_fs.mount.clone(),
            order.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            receipt.volumes[0].parent.is_some(),
            round == 2,
            "round {round}: {receipt:?}"
        );
        let held = crate::standby::copy::HeldCuts::new(&standby_fs.mount);
        let copy = held.path("default", "db", "/data", &receipt.name).unwrap();
        assert_eq!(std::fs::read(copy.join("wal")).unwrap(), content);
        let (status, body) = post_json(
            format!("http://{leader}/v1/standby/report"),
            serde_json::to_value(crate::standby::worker::CutReport {
                node: "e2e-standby".into(),
                app: db(),
                generation: receipt.generation,
                cut: crate::standby::worker::cut_of(&receipt),
            })
            .unwrap(),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let recorded = council
            .desired_state()
            .await
            .standbys
            .get(&db())
            .cloned()
            .unwrap();
        assert_eq!(recorded.last_cut.unwrap().name, receipt.name);
    }
}

/// #2114 on real Btrfs, through the home's real API: a volume whose files
/// an entrypoint gave to a service user (the root too, at mode 0700, as
/// PostgreSQL's does) is copied to the standby, failed over onto it, and
/// keeps every owner and its root's mode through its first start there.
/// The cut carries the container user the home had handed the volume to;
/// a volume the home never handed over is still handed over on its first
/// start.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
async fn btrfs_a_failed_over_volume_keeps_its_files_owners_through_the_first_start() {
    use crate::grill::volume::{OwnershipPlan, VolumeManager, VolumeOwner, hand_to_container_user};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mapped = |container: u32| {
        let host = crate::grill::userns::host_id(container).unwrap();
        VolumeOwner {
            uid: host,
            gid: host,
        }
    };
    let owner_of = |path: &std::path::Path| {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        (
            VolumeOwner {
                uid: metadata.uid(),
                gid: metadata.gid(),
            },
            metadata.mode() & 0o7777,
        )
    };
    for (round, handed_over) in [(1u64, true), (2, false)] {
        let home_fs = crate::standby::copy::tests::BtrfsMount::new();
        let standby_fs = crate::standby::copy::tests::BtrfsMount::new();
        let live = VolumeManager::new(&home_fs.mount)
            .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
            .unwrap();
        std::fs::create_dir(live.join("base")).unwrap();
        std::fs::write(live.join("base/rows"), b"1").unwrap();
        std::fs::write(live.join("config"), b"2").unwrap();
        let service = mapped(999);
        if handed_over {
            assert_eq!(
                hand_to_container_user(&home_fs.mount, &live, mapped(0)).unwrap(),
                OwnershipPlan::HandOver
            );
            // What PostgreSQL's entrypoint does: the data directory and its
            // files go to its service user, the root to mode 0700. One
            // file stays the image user's.
            for path in [live.clone(), live.join("base"), live.join("base/rows")] {
                std::os::unix::fs::lchown(&path, Some(service.uid), Some(service.gid)).unwrap();
            }
            std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let (home_name, standby_name) = (format!("own-home-{round}"), format!("own-sb-{round}"));
        let council = council_with_standby(&home_name, &standby_name).await;
        let home = node_api(&council, &home_name, home_fs.mount.clone()).await;
        record_orders(&council, &home_name).await;
        let order = record_orders(&council, &standby_name).await.remove(0);
        let receipt = crate::standby::worker::copy_cut(
            reqwest::Client::new(),
            None,
            format!("http://{home}"),
            standby_fs.mount.clone(),
            order.clone(),
        )
        .await
        .unwrap();
        let expected = handed_over.then_some(mapped(0));
        assert_eq!(receipt.volumes[0].owner, expected, "round {round}");

        let cut = crate::standby::worker::cut_of(&receipt);
        crate::standby::activate::activate(
            &standby_fs.mount,
            "default",
            "db",
            &[("/data".to_string(), None)],
            &cut,
            &home_name,
            crate::moves::MoveId(7),
            1,
        )
        .unwrap();
        let new_live = crate::grill::volume::managed_host_path(
            &standby_fs.mount,
            "default",
            "db",
            std::path::Path::new("/data"),
        )
        .unwrap();
        let plan = hand_to_container_user(&standby_fs.mount, &new_live, mapped(0)).unwrap();
        if handed_over {
            assert_eq!(plan, OwnershipPlan::Keep);
            assert_eq!(owner_of(&new_live), (service, 0o700));
            assert_eq!(owner_of(&new_live.join("base/rows")).0, service);
            assert_eq!(owner_of(&new_live.join("config")).0, mapped(0));
        } else {
            assert_eq!(plan, OwnershipPlan::HandOver);
            assert_eq!(owner_of(&new_live.join("config")).0, mapped(0));
            assert_eq!(owner_of(&new_live), (mapped(0), 0o755));
        }
    }
}

/// A leader's API with `capabilities` as the nodes' capability reports
/// (node name, whether its volumes take cuts).
async fn leader_api_with_capabilities(
    council: &Arc<CouncilNode>,
    capabilities: &[(&str, bool)],
) -> std::net::SocketAddr {
    let mut state = crate::reporting::aggregator::AggregatedState::default();
    for (name, snapshots) in capabilities {
        state.capabilities.insert(
            NodeId::new(*name),
            crate::reporting::types::NodeCapabilityReport {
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
    let (_reports_tx, reports_rx) = tokio::sync::watch::channel(state);
    // The sender may go: the receiver keeps the last value.
    let (tx, _rx) = mpsc::channel::<crate::bun::agent::AgentCommand>(32);
    let router = crate::bun::api::router_with_upgrade(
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
        None,
        0,
        None,
        None,
        Some(reports_rx),
        "default".to_string(),
        Some("api-leader".to_string()),
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        crate::bun::capabilities::StaticCapabilities::default(),
        crate::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    address
}

async fn apply_db(address: std::net::SocketAddr) -> (u16, String) {
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/apply"))
        .body(
            "[app.db]\nimage = 'postgres:17'\n[[app.db.volumes]]\npath = '/data'\n\
             [app.db.standby]\nmax_loss = '5m'\n",
        )
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

/// The leader refuses a standby the cluster can't give, through
/// `standby_refusal_on_leader`: no node with Btrfs volumes is a 400 by
/// name, and a leader that has heard no capability report yet answers 503
/// "run it again" rather than claiming there's none.
#[tokio::test]
async fn the_leader_refuses_a_standby_by_what_the_nodes_report() {
    let council = single_node_leader().await;
    let unheard = leader_api_with_capabilities(&council, &[]).await;
    let (status, body) = apply_db(unheard).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("hasn't heard"), "{body}");

    let none = leader_api_with_capabilities(&council, &[("a", false), ("b", false)]).await;
    let (status, body) = apply_db(none).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("[storage] volumes"), "{body}");
    assert!(council.desired_state().await.apps.get(&db()).is_none());

    let some = leader_api_with_capabilities(&council, &[("a", false), ("b", true)]).await;
    let (status, body) = apply_db(some).await;
    assert!(!body.contains("[standby]"), "{status}: {body}");
}

/// Review of #3385: while the leader waits out a dead home, its copy goes on
/// ageing, but nothing is being written to lose. `relish wtf` and `inspect`
/// must judge the copy by its age when the home was last heard from, as the
/// leader's failover does, or they'd send an operator to fail the app over
/// by hand just before the leader does it.
#[tokio::test]
async fn a_dead_homes_copy_is_judged_by_its_age_at_the_homes_last_word() {
    let council = council_with_standby("ev-home", "ev-standby").await;
    let dir = tempfile::tempdir().unwrap();
    let leader = node_api_full(
        &council,
        "ev-leader",
        dir.path().to_path_buf(),
        &["ev-standby"],
        |router| router,
    )
    .await;
    // Five minutes' window: a copy is too old at four.
    let taken = crate::mustard::stats::now_unix_ms() - 250_000;
    record_cut(&council, "ev-standby", 1, taken).await;
    for (silent_secs, withheld) in [(100, false), (1, true)] {
        // The leader took over that long ago and has heard nothing since.
        *council.writer_contacts().lock().await = Default::default();
        council.writer_contacts().lock().await.observe_term(
            council.current_term(),
            std::time::Instant::now() - std::time::Duration::from_secs(silent_secs),
        );
        let apps: serde_json::Value = reqwest::get(format!("http://{leader}/v1/diagnostics/apps"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let standby = &apps[0]["standby"];
        let state = if withheld { "stale" } else { "current" };
        assert_eq!(standby["state"], state, "silent {silent_secs}s: {apps}");
        assert_eq!(
            standby["withheld"]
                .as_str()
                .is_some_and(|why| why.contains("max_loss of 5m")),
            withheld,
            "silent {silent_secs}s: {standby}"
        );
    }
}

/// Review of #3385: a failover and a writer lease count the home's silence
/// from the contacts' clock, so only the leader's own rounds may start it. A
/// read in a term they haven't seen leaves them as they were, and judges the
/// copy as if the home had been heard from now.
#[tokio::test]
async fn reading_the_evidence_never_starts_the_leases_clock() {
    let council = council_with_standby("rd-home", "rd-standby").await;
    let dir = tempfile::tempdir().unwrap();
    let leader = node_api_full(
        &council,
        "rd-leader",
        dir.path().to_path_buf(),
        &["rd-standby"],
        |router| router,
    )
    .await;
    let taken = crate::mustard::stats::now_unix_ms() - 250_000;
    record_cut(&council, "rd-standby", 1, taken).await;
    let mut older = crate::moves::writer_lease::WriterContacts::new();
    older.observe_term(
        council.current_term() - 1,
        std::time::Instant::now() - std::time::Duration::from_secs(100),
    );
    for contacts in [Default::default(), older] {
        let before = format!("{contacts:?}");
        *council.writer_contacts().lock().await = contacts;
        for path in ["/v1/diagnostics/apps", "/v1/cluster/summary"] {
            let answer = reqwest::get(format!("http://{leader}{path}"))
                .await
                .unwrap();
            assert!(answer.status().is_success(), "{path}: {}", answer.status());
            let body: serde_json::Value = answer.json().await.unwrap();
            if path == "/v1/diagnostics/apps" {
                assert_eq!(body[0]["standby"]["state"], "stale", "{body}");
            }
            let after = format!("{:?}", council.writer_contacts().lock().await);
            assert_eq!(after, before, "{path} changed the contacts");
        }
    }
}
