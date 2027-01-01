//! A move's hashing on a real source and target, held or slowed with the
//! test gate (#3138).
//!
//! These are unit tests, not `tests/suite` ones, because they need
//! [`gate_hashing`](super::serving::gate_hashing), which is `#[cfg(test)]`:
//! only the library's own test build compiles it (#3190). One in-memory
//! council leads and the test plays both nodes, each with its own API on a
//! loopback port, as `tests/suite/moves.rs` does for the moves that need no
//! gate.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::bun::moves::{Watch, leader_round};
use crate::cluster::move_guard::MoveGuard;
use crate::cluster::orchestrate::{NodeAssignment, NodeAssignments};
use crate::council::log_store::MemLogStore;
use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use crate::council::node::CouncilNode;
use crate::council::state_machine::CouncilStateMachine;
use crate::council::types::{CouncilConfig, CouncilNodeInfo, CouncilResponse, RaftRequest};
use crate::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};
use crate::moves::serving::VolumeTransferPolicy;
use crate::moves::{MovePhase, MoveRecord};

// `single_node_leader`, `api_router`, `post`, `assignment_of` and `node_api`
// are copied in `tests/suite/moves.rs`: the library's unit tests and
// the suite can't share code (#3190), so a fix to one goes in both.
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

fn api_router(council: &Arc<CouncilNode>) -> axum::Router {
    let (tx, _rx) = mpsc::channel(8);
    crate::bun::api::router(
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
    let (epochs, moves) = crate::moves::node_view(&desired, &node_id);
    let mut apps = Vec::new();
    if !ordinals.is_empty() {
        apps.push(NodeAssignment {
            name: app.into(),
            namespace: "default".into(),
            ordinals,
            spec: desired.apps[&web].clone(),
            held: false,
            existing_volumes_only: false,
        });
    }
    NodeAssignments {
        apps,
        epochs,
        moves,
        ..Default::default()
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
    mpsc::Sender<crate::bun::agent::AgentCommand>,
) {
    let (tx, mut rx) = mpsc::channel::<crate::bun::agent::AgentCommand>(32);
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            if let crate::bun::agent::AgentCommand::VolumesDir { response } = command {
                let _ = response.send(volumes_dir.clone());
            }
        }
    });
    let router = crate::bun::api::router_with_upgrade(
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

/// Two nodes of a development cluster and a volume app `db` on the first,
/// with a cold move of it to the second asked for: what the slow-hash tests
/// start from.
struct VolumeMove {
    /// The source node's name.
    a: String,
    /// The target node's name.
    b: String,
    council: Arc<CouncilNode>,
    a_dir: tempfile::TempDir,
    b_dir: tempfile::TempDir,
    a_address: std::net::SocketAddr,
    a_agent: mpsc::Sender<crate::bun::agent::AgentCommand>,
    b_agent: mpsc::Sender<crate::bun::agent::AgentCommand>,
    directory: tokio::sync::watch::Receiver<crate::mustard::directory::NodeDirectory>,
    _directory_tx: tokio::sync::watch::Sender<crate::mustard::directory::NodeDirectory>,
    http: crate::cluster::ClusterHttp,
    record: MoveRecord,
}

const INSECURE: VolumeTransferPolicy = VolumeTransferPolicy {
    allow_insecure: true,
};

impl VolumeMove {
    /// `files` are written into the source's `/data` volume first. The
    /// nodes are `{test}-a` and `{test}-b`: the gate and the hashing jobs
    /// are kept per node name for the whole process, and `cargo test` runs
    /// every unit test in one process, so each test names its own nodes.
    async fn start(test: &str, files: &[(&str, Vec<u8>)]) -> Self {
        let a = format!("{test}-a");
        let b = format!("{test}-b");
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
                        node_id: NodeId::new(&a),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }],
            })
            .await
            .unwrap();
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        let a_live = crate::grill::volume::VolumeManager::new(a_dir.path().to_path_buf())
            .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
            .unwrap();
        for (name, contents) in files {
            std::fs::write(a_live.join(name), contents).unwrap();
        }
        let (a_address, a_agent) =
            node_api(&council, &a, a_dir.path().to_path_buf(), Some(INSECURE)).await;
        let (_b_address, b_agent) =
            node_api(&council, &b, b_dir.path().to_path_buf(), Some(INSECURE)).await;
        let (status, body) = post(
            &router,
            "/v1/moves",
            &serde_json::json!({"app": "db", "namespace": "default", "to": b}).to_string(),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let record: MoveRecord = serde_json::from_str(&body).unwrap();
        let mut directory = crate::mustard::directory::NodeDirectory::default();
        directory.endpoints.insert(
            NodeId::new(&a),
            crate::mustard::directory::NodeEndpoints {
                api_address: a_address,
                reporting_address: a_address,
            },
        );
        let (_directory_tx, directory) = tokio::sync::watch::channel(directory);
        Self {
            a,
            b,
            council,
            a_dir,
            b_dir,
            a_address,
            a_agent,
            b_agent,
            directory,
            _directory_tx,
            http: crate::cluster::ClusterHttp::plaintext(),
            record,
        }
    }

    /// One reconciler pass of `node`, as its placement reconciler runs it;
    /// what it reported to the leader.
    async fn pass(&self, guard: &mut MoveGuard, node: &str) -> Vec<crate::moves::node::MoveReport> {
        let agent = if node == self.a {
            &self.a_agent
        } else {
            &self.b_agent
        };
        let mut assignments = assignment_of(&self.council, node, "db").await;
        let links = crate::cluster::move_guard::VolumeLinks {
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
        self.pass(node_b, &self.b).await;
        self.leader_until(MovePhase::Prepared).await;
        self.pass(node_a, &self.a).await;
        self.leader_until(MovePhase::SourceFenced).await;
    }

    /// The move, as the council records it.
    async fn the_move(&self) -> MoveRecord {
        self.council
            .desired_state()
            .await
            .moves
            .records
            .values()
            .next_back()
            .cloned()
            .unwrap()
    }

    /// One round of the leader's loop, with both nodes alive.
    async fn round(&self) {
        leader_round(
            &self.council,
            &[NodeId::new(&self.a), NodeId::new(&self.b)],
            &mut Watch::with_down_after(std::time::Duration::ZERO),
        )
        .await;
    }

    /// Run the leader's loop until the move reaches `phase`, or fail.
    async fn leader_until(&self, phase: MovePhase) {
        for _ in 0..10 {
            if self.the_move().await.phase == phase {
                return;
            }
            self.round().await;
        }
        panic!("the move stopped at {}", self.the_move().await.phase);
    }
}

/// What `reports` say of the source's hashing: bytes, entries, done.
fn hashing_in(reports: &[crate::moves::node::MoveReport]) -> Option<(u64, u64, bool)> {
    reports.iter().find_map(|report| match report {
        crate::moves::node::MoveReport::Hashing {
            bytes,
            entries,
            done,
            ..
        } => Some((*bytes, *entries, *done)),
        _ => None,
    })
}

/// What the source's job says of its hashing: bytes, entries, done.
fn hashed_on(node: &str, id: crate::moves::MoveId) -> Option<(u64, u64, bool)> {
    crate::moves::serving::hashing(node, id)
        .map(|counts| (counts.bytes, counts.entries, counts.done))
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
    let cluster = VolumeMove::start("held", &files).await;
    let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let holding = held.clone();
    crate::moves::serving::gate_hashing(
        &cluster.a,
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
        hashing_in(&cluster.pass(&mut node_a, &cluster.a).await),
        None,
        "nothing is hashed until the target asks"
    );

    // The target asks; the source starts hashing and says how far it is.
    let hashing = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let from_b = cluster.pass(&mut node_b, &cluster.b).await;
            assert!(
                from_b.iter().any(|report| matches!(
                    report,
                    crate::moves::node::MoveReport::Importing { bytes: 0, .. }
                )),
                "the target has nothing to write yet: {from_b:?}"
            );
            let from_a = cluster.pass(&mut node_a, &cluster.a).await;
            if let Some(counts) = hashing_in(&from_a).filter(|(bytes, _, _)| *bytes > 0) {
                break counts;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the source never reported its hashing");
    assert!(hashing.0 < total && !hashing.2, "{hashing:?}");
    cluster.round().await;
    let moving = cluster.the_move().await;
    assert_eq!(moving.phase, MovePhase::SourceFenced);
    // #3178: the leader notes the hashing in the record, so `relish move
    // status` can say how far it is.
    let noted = moving.transfer.expect("the leader notes the hashing");
    assert_eq!(noted.stage, crate::moves::TransferStage::Hashing);
    assert!(noted.bytes > 0 && noted.bytes < total, "{noted:?}");
    assert!(
        cluster
            .council
            .move_reports()
            .lock()
            .await
            .iter()
            .any(|report| matches!(
                report,
                crate::moves::node::MoveReport::Hashing { node, .. } if node.0 == cluster.a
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
            cluster.pass(&mut node_a, &cluster.a).await;
            cluster.pass(&mut node_b, &cluster.b).await;
            cluster.round().await;
            if cluster.the_move().await.phase != MovePhase::SourceFenced {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the import never finished");
    assert_eq!(
        hashed_on(&cluster.a, cluster.record.id),
        Some((total, 2, true)),
        "every byte hashed once, whoever asked"
    );
    cluster.leader_until(MovePhase::ActivationAuthorised).await;
    cluster.pass(&mut node_b, &cluster.b).await;
    let b_live = cluster.b_dir.path().join("default/db/data");
    assert_eq!(std::fs::read(b_live.join("table")).unwrap(), files[1].1);
    assert_eq!(std::fs::read(b_live.join("ledger")).unwrap(), files[0].1);
    crate::moves::serving::gate_hashing(&cluster.a, None);
}

/// A move cancelled while the source hashes: the source stops reading the
/// volume (the replica runs on it again), and the target stops asking.
#[tokio::test]
async fn a_move_cancelled_while_the_source_hashes_stops_the_hashing() {
    let files = [("table", vec![7u8; 8 << 20])];
    let cluster = VolumeMove::start("cancelled", &files).await;
    // Slow, not held: about 50 ms for every 64 KiB, so six seconds in all
    // if nothing stops it.
    let read = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let reading = read.clone();
    crate::moves::serving::gate_hashing(
        &cluster.a,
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
            cluster.pass(&mut node_b, &cluster.b).await;
            let from_a = cluster.pass(&mut node_a, &cluster.a).await;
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
            crate::moves::MoveChange::Cancel {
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
    let from_a = cluster.pass(&mut node_a, &cluster.a).await;
    assert_eq!(hashing_in(&from_a), None);
    assert_eq!(hashed_on(&cluster.a, cluster.record.id), None);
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
            let from_b = cluster.pass(&mut node_b, &cluster.b).await;
            if from_b.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the target kept its import after the cancel");
    assert!(cluster.a_dir.path().join("default/db/data/table").exists());
    crate::moves::serving::gate_hashing(&cluster.a, None);
}
