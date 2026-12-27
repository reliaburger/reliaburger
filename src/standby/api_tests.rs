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
        None,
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
