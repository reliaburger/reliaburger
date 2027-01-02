//! Integration tests for async image builds (Phase 12, F2; durability
//! and delegation hardened in 12b.2).
//!
//! The async shape is the testable half on any platform: submit
//! returns 202 or an honest 503, status polling round-trips, unknown
//! ids 404, delegation transfers the context and retries across
//! builders, and Raft-tracked build records survive an API restart.
//! The full build (buildah + a real registry push) runs under
//! `RELIABURGER_BUILDAH_TESTS=1` in the Lima VM.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reliaburger::bun::agent::BunAgent;
use reliaburger::bun::api;
use reliaburger::bun::api::NodeMembershipInfo;
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use reliaburger::council::node::CouncilNode;
use reliaburger::council::state_machine::CouncilStateMachine;
use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo};
use reliaburger::grill::{PortAllocator, ProcessGrill};
use tokio::sync::{RwLock, mpsc, watch};
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
#[path = "support/runc_residue.rs"]
mod runc_residue;
#[path = "support/task_harness.rs"]
mod task_harness;
use task_harness::TestTasks;

/// The internal `/v1/build/run` and `/v1/build/track` endpoints require
/// the cluster service token; the harness configures one so those
/// paths can be exercised as the system principal.
const TEST_SERVICE_TOKEN: &str = "rbrg_test_service_token";

/// Optional pieces for the harness: a council, a membership table and the
/// local registry port.
#[derive(Default)]
struct HarnessOptions {
    council: Option<Arc<CouncilNode>>,
    node_name: Option<String>,
    membership: Option<Vec<NodeMembershipInfo>>,
    registry_port: u16,
    pickle_catalog: Option<Arc<RwLock<reliaburger::pickle::types::ManifestCatalog>>>,
    require_signatures: bool,
    /// Build settings; the gated Buildah tests give each harness its own
    /// Buildah storage so they can inspect what a build left behind.
    build_settings: Option<reliaburger::bun::build_runner::BuildSettings>,
    /// The architecture this node reports, as `std::env::consts::ARCH`
    /// spells it. Empty when unset, which is a node that doesn't know.
    architecture: String,
    /// Members gossip has declared dead.
    down: Vec<NodeMembershipInfo>,
    /// Binds an applied image's tag to the digest the catalogue holds.
    binder: Option<reliaburger::pickle::binding::ImageBinder>,
}

struct Harness {
    base_url: String,
    _tasks: TestTasks,
}

impl Harness {
    async fn start(options: HarnessOptions) -> Self {
        Self::start_on(ProcessGrill::new(), options).await
    }

    /// A node whose workloads run on `grill`.
    async fn start_on<G>(grill: G, options: HarnessOptions) -> Self
    where
        G: reliaburger::grill::Grill + Clone + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let shutdown = CancellationToken::new();
        let port_allocator = PortAllocator::new(44000, 45000);
        let agent_shutdown = shutdown.clone();
        let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, agent_shutdown);
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        let deploy_history = agent.deploy_history_handle();
        let agent_task = tokio::spawn(async move {
            agent.run().await;
            drop(agent);
            drop(volumes);
        });

        // No state reports, as on every node but the leader: nothing here
        // may depend on which node takes a build (#3442).
        let aggregated = reliaburger::reporting::aggregator::AggregatedState::default();
        // A dropped sender is fine: `borrow()` keeps serving the last value.
        let (_aggregated_tx, aggregated_rx) = watch::channel(aggregated);

        let known = api::KnownMembers::default();
        known
            .refresh(
                roster(
                    options.membership.as_deref().unwrap_or_default(),
                    &options.down,
                ),
                &Default::default(),
                std::time::Instant::now(),
            )
            .await;
        let capabilities = node_capabilities(
            options.node_name.as_deref().unwrap_or_default(),
            &options.architecture,
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = api::router_with_upgrade(
            cmd_tx,
            None,
            None,
            Some(deploy_history),
            options.pickle_catalog,
            None,
            options.council,
            None,
            Some(TEST_SERVICE_TOKEN.to_string()),
            None,
            options
                .membership
                .map(|members| Arc::new(RwLock::new(members))),
            None,
            None,
            9117,
            None,
            None,
            Some(aggregated_rx),
            "default".to_string(),
            options.node_name,
            options.build_settings.unwrap_or_else(|| {
                reliaburger::bun::build_runner::BuildSettings::with_timeout(600)
            }),
            reliaburger::cluster::ClusterHttp::plaintext(),
            if options.registry_port == 0 {
                5050
            } else {
                options.registry_port
            },
            "http",
            256 * 1024 * 1024,
            options.require_signatures,
            capabilities,
            reliaburger::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
            None,
        )
        .layer(axum::Extension(known));
        let app = match options.binder {
            Some(binder) => app.layer(axum::Extension(binder)),
            None => app,
        };
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await
                .ok();
        });

        let base_url = format!("http://127.0.0.1:{port}");
        for _ in 0..20 {
            if reqwest::get(format!("{base_url}/v1/health")).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Self {
            base_url,
            _tasks: TestTasks::new(shutdown, vec![agent_task, server_task]),
        }
    }
}

/// What a node named `name` with this `architecture` knows about itself.
fn node_capabilities(
    name: &str,
    architecture: &str,
) -> reliaburger::bun::capabilities::StaticCapabilities {
    reliaburger::bun::capabilities::StaticCapabilities {
        node_id: name.to_string(),
        architecture: architecture.to_string(),
        ..Default::default()
    }
}

/// Gossip's roster: `live` members alive, `down` ones dead.
fn roster(live: &[NodeMembershipInfo], down: &[NodeMembershipInfo]) -> Vec<api::RosterMember> {
    use reliaburger::mustard::state::NodeState;
    let member = |info: &NodeMembershipInfo, state| api::RosterMember {
        info: info.clone(),
        gossip_address: info.address,
        state,
        incarnation: 1,
        labels: reliaburger::meat::NodeLabels::Heard(Default::default()),
    };
    live.iter()
        .map(|info| member(info, NodeState::Alive))
        .chain(down.iter().map(|info| member(info, NodeState::Dead)))
        .collect()
}

/// Raft timings for councils these tests only need as a stable leader.
/// The leader is taken once, and a heartbeat starved for a few hundred
/// milliseconds on a busy or instrumented host would end a sub-second
/// election timeout and depose it; one to two seconds leaves room for that
/// (#2801).
fn stable_council_config() -> CouncilConfig {
    CouncilConfig {
        heartbeat_interval_ms: 50,
        election_timeout_min_ms: 1000,
        election_timeout_max_ms: 2000,
        snapshot_threshold: 100,
        max_in_snapshot_log_to_keep: 50,
    }
}

/// A single-node council, initialised so it becomes leader.
async fn single_node_leader() -> Arc<CouncilNode> {
    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let node = CouncilNode::new(
        1,
        stable_council_config(),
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
        CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "node-1".to_string()),
    );
    node.initialize(members).await.unwrap();

    let node = Arc::new(node);
    wait_until_leading(&node).await;
    node
}

/// Wait until `node`, a council that has just initialised itself as its
/// only voter, leads. That takes milliseconds; the minute only catches a
/// council that never elects, which would otherwise surface later as a
/// confusing refused write (#2955).
async fn wait_until_leading(node: &CouncilNode) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !node.is_leader().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the single-voter council never became leader"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A single-node leader council with a bootstrapped CA hierarchy + OIDC
/// config, so it can sign the build-signer CSR (code-signing EKU) that
/// `require_signatures` builds need.
async fn single_node_leader_with_security() -> Arc<CouncilNode> {
    let wrapping_ikm = b"test-wrapping-material-32bytes!!";
    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let node = CouncilNode::new(
        1,
        stable_council_config(),
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        Some(*wrapping_ikm),
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    let mut members = BTreeMap::new();
    members.insert(
        1u64,
        CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "node-1".to_string()),
    );
    node.initialize(members).await.unwrap();
    let node = Arc::new(node);
    wait_until_leading(&node).await;

    let hierarchy =
        reliaburger::sesame::ca::generate_ca_hierarchy("test-cluster", wrapping_ikm).unwrap();
    let oidc_config = reliaburger::sesame::oidc::generate_oidc_keypair(
        "https://test.reliaburger.dev",
        wrapping_ikm,
    )
    .unwrap();
    let security_state = reliaburger::sesame::types::SecurityState {
        certificate_authorities: vec![
            reliaburger::sesame::types::CertificateAuthority {
                private_key_wrapped: None,
                ..hierarchy.root.ca
            },
            hierarchy.node.ca,
            hierarchy.workload.ca,
            hierarchy.ingress.ca,
        ],
        age_keypairs: vec![],
        api_tokens: vec![],
        join_tokens: vec![],
        next_serial: 10,
        oidc_signing_config: Some(oidc_config),
        retiring_oidc_keys: Vec::new(),
        crl: reliaburger::sesame::types::Crl::default(),
        secret_seals: std::collections::BTreeMap::new(),
        node_leaves: std::collections::BTreeMap::new(),
        pending_intermediates: Vec::new(),
    };
    node.write(reliaburger::council::types::RaftRequest::SecurityStateInit(
        Box::new(security_state),
    ))
    .await
    .unwrap();
    node
}

fn buildah_present() -> bool {
    std::process::Command::new("buildah")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// A pickle registry on an ephemeral port; returns (port, catalog, guard).
async fn start_registry() -> (
    u16,
    Arc<RwLock<reliaburger::pickle::types::ManifestCatalog>>,
    CancellationToken,
    tempfile::TempDir,
) {
    start_registry_with_council(None).await
}

/// A pickle registry backed by the supplied council when the test needs
/// registry writes and subsequent Raft commands to share one catalogue.
async fn start_registry_with_council(
    council: Option<Arc<CouncilNode>>,
) -> (
    u16,
    Arc<RwLock<reliaburger::pickle::types::ManifestCatalog>>,
    CancellationToken,
    tempfile::TempDir,
) {
    use reliaburger::pickle::api::router as pickle_router;
    use reliaburger::pickle::types::ManifestCatalog;

    let dir = tempfile::tempdir().unwrap();
    let catalog = Arc::new(RwLock::new(ManifestCatalog::default()));
    let state = registry_state(dir.path(), Arc::clone(&catalog), council);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = pickle_router(state);
    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
            .await
            .ok();
    });
    (port, catalog, shutdown, dir)
}

/// Pickle state over the blobs under `dir` and `catalog`. The test registry
/// serves one; a test that pulls as a node builds a second over the same
/// directory, the way a node's runtime shares its registry's blob store.
fn registry_state(
    dir: &std::path::Path,
    catalog: Arc<RwLock<reliaburger::pickle::types::ManifestCatalog>>,
    council: Option<Arc<CouncilNode>>,
) -> reliaburger::pickle::api::PickleState {
    reliaburger::pickle::api::PickleState {
        store: Arc::new(reliaburger::pickle::store::BlobStore::new(
            dir.join("blobs"),
        )),
        catalog,
        node_raft_id: 1,
        council,
        forwarder: None,
        test_leases: Default::default(),
        repository_writers: Default::default(),
        persist_path: None,
        auth: None,
        require_read_auth: false,
        allow_unauthenticated_bootstrap: true,
        quota: reliaburger::pickle::registry_auth::QuotaConfig::default(),
        sessions: reliaburger::pickle::registry_auth::UploadSessions::new(
            reliaburger::pickle::registry_auth::DEFAULT_UPLOAD_TTL,
        ),
    }
}

/// Tar a trivial context and upload it to the given registry port;
/// returns the digest.
async fn upload_trivial_context(registry_port: u16) -> String {
    let context_dir = tempfile::tempdir().unwrap();
    std::fs::write(context_dir.path().join("hello.txt"), b"hello").unwrap();
    std::fs::write(
        context_dir.path().join("Dockerfile"),
        b"FROM scratch\nCOPY hello.txt /hello.txt\n",
    )
    .unwrap();
    let tar_bytes = reliaburger::pickle::build::tar_context(context_dir.path()).unwrap();
    let digest = reliaburger::pickle::build::digest_of(&tar_bytes);
    let upload_url = reliaburger::pickle::build::context_upload_url("http", registry_port, &digest);
    let response = reqwest::Client::new()
        .post(&upload_url)
        .body(tar_bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201, "context upload failed");
    digest
}

/// The `/v1/capabilities` of a node that says `architecture`, and whether it
/// has Buildah.
fn capabilities_route(name: &str, architecture: &str, buildah: bool) -> axum::Router {
    use reliaburger::bun::capabilities::{ClusterCapabilities, WiredSubsystems};
    let statics = node_capabilities(name, architecture);
    let answer = move || async move {
        let mut report = ClusterCapabilities::derive(&statics, &WiredSubsystems::default());
        report.buildah = Some(buildah);
        axum::Json(report)
    };
    axum::Router::new().route("/v1/capabilities", axum::routing::get(answer))
}

/// A mock builder node: accepts `/v1/build/run` (or refuses it) and
/// serves a canned status for the remote build id.
async fn start_mock_builder(
    name: &str,
    refuse_runs: bool,
) -> (std::net::SocketAddr, CancellationToken) {
    use axum::routing::{get, post};
    let app = capabilities_route(name, "x86_64", true)
        .route(
            "/v1/build/run",
            post(move || async move {
                if refuse_runs {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({ "error": "boom" })),
                    )
                } else {
                    (
                        axum::http::StatusCode::ACCEPTED,
                        axum::Json(serde_json::json!({ "build_id": 7 })),
                    )
                }
            }),
        )
        .route(
            "/v1/build/7",
            get(|| async {
                axum::Json(serde_json::json!({ "status": "completed", "image": "hello:v1" }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
            .await
            .ok();
    });
    (addr, shutdown)
}

/// Without buildah and without peers, a submit is an honest 503 — not
/// the old 501, and not a hang.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_without_any_builder_is_503() {
    assert!(
        !buildah_present(),
        "this negative-path test requires a host without Buildah"
    );
    let harness = Harness::start(HarnessOptions::default()).await;

    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "app",
            "context_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "spec": { "context": ".", "destination": "pickle://app:v1" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 503);
}

/// Submit a build of `destination` declaring `namespace`, as the unscoped
/// anonymous bootstrap principal, and return the status and body.
async fn submit_namespaced_build(
    harness: &Harness,
    destination: &str,
    namespace: Option<&str>,
) -> (u16, String) {
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "app",
            "context_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "spec": { "context": ".", "destination": destination, "namespace": namespace },
        }))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

/// #1066: a build that declares a namespace pushes into that namespace or
/// not at all. The refusal is the API's own (a raw call, no council, no
/// `relish` validation in front of it), and it names the fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespaced_build_with_a_destination_outside_its_namespace_is_a_400() {
    let harness = Harness::start(HarnessOptions::default()).await;

    let (status, body) =
        submit_namespaced_build(&harness, "pickle://app:v1", Some("production")).await;
    assert_eq!(status, 400, "{body}");
    let error: serde_json::Value = serde_json::from_str(&body).unwrap();
    let error = error["error"].as_str().unwrap();
    assert!(error.contains("pickle://production/app:v1"), "{error}");

    let (status, body) =
        submit_namespaced_build(&harness, "pickle://staging/app:v1", Some("production")).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("staging"), "{body}");
}

/// #1066: a destination in the build's own namespace, and an unscoped
/// build of a bare name, both get past admission (to the 503 of a host
/// without Buildah, or a 202 where Buildah is installed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_namespace_and_unscoped_builds_are_admitted() {
    let harness = Harness::start(HarnessOptions::default()).await;
    for (destination, namespace) in [
        ("pickle://production/app:v1", Some("production")),
        ("pickle://app:v1", None),
    ] {
        let (status, body) = submit_namespaced_build(&harness, destination, namespace).await;
        assert!(
            status == 503 || status == 202,
            "{destination} in {namespace:?}: {status} {body}"
        );
    }
}

/// JOB2 residual: the registry destination is server-owned. A request
/// that smuggles a `registry_port` (trying to point a privileged Bun at
/// an arbitrary localhost service) is rejected as a bad request, not
/// silently honoured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_submit_rejects_a_smuggled_registry_port() {
    let harness = Harness::start(HarnessOptions::default()).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "app",
            "context_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "registry_port": 5050,
            "spec": { "context": ".", "destination": "pickle://app:v1" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
}

/// JOB2: `/v1/build/run` (the peer-delegation path) rejects a context digest
/// that isn't a well-formed OCI digest — before the buildah check and before
/// the digest is ever turned into a temp path. `sha256:../../x` must not be
/// able to escape the build sandbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_run_rejects_a_traversal_context_digest() {
    let harness = Harness::start(HarnessOptions::default()).await;

    for bad in [
        "sha256:../../etc/passwd",
        "sha256:../evil",
        "not-a-digest",
        "sha256:short",
    ] {
        let response = reqwest::Client::new()
            .post(format!("{}/v1/build/run", harness.base_url))
            .json(&serde_json::json!({
                "name": "app",
                "context_digest": bad,
                "spec": { "context": ".", "destination": "pickle://app:v1" },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            400,
            "digest {bad:?} should be rejected with 400"
        );
    }
}

/// JOB1: `/v1/build/run` requires the system principal — a valid digest from a
/// caller without the cluster service token is refused (403) before any build
/// runs. (A malformed digest is rejected earlier with 400 by the test above.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_run_requires_the_system_principal() {
    let harness = Harness::start(HarnessOptions::default()).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build/run", harness.base_url))
        .json(&serde_json::json!({
            "name": "app",
            "context_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "spec": { "context": ".", "destination": "pickle://app:v1" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 403);
}

/// The durable tracking endpoint is node-to-node only, like the other
/// internal build/batch endpoints (JOB1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_track_requires_the_system_principal() {
    let harness = Harness::start(HarnessOptions::default()).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build/track", harness.base_url))
        .json(&serde_json::json!({
            "op": "update",
            "build_id": 1,
            "state": { "status": "running" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 403);
}

/// JOB6: a build spec whose Dockerfile path tries to escape the context
/// (`../../outside`) is rejected before Buildah runs. Driven through the
/// system-principal `/v1/build/run` path so it exercises the real
/// handler, not just the pure validator.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_run_rejects_a_dockerfile_escape() {
    let harness = Harness::start(HarnessOptions::default()).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build/run", harness.base_url))
        .bearer_auth(TEST_SERVICE_TOKEN)
        .json(&serde_json::json!({
            "name": "app",
            "context_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "spec": {
                "context": ".",
                "dockerfile": "../../outside",
                "destination": "pickle://app:v1",
            },
        }))
        .send()
        .await
        .unwrap();
    // The build never starts: an escaping Dockerfile is a 503 (no
    // buildah on this host) or a rejected build, never a 202 that runs.
    assert_ne!(
        response.status().as_u16(),
        202,
        "an escaping Dockerfile must not start a build"
    );
}

/// Unknown build ids are 404, not empty objects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_build_id_is_404() {
    let harness = Harness::start(HarnessOptions::default()).await;
    let response = reqwest::get(format!("{}/v1/build/999", harness.base_url))
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 404);
}

/// 12b.2 (JOB5): delegation copies the context blob between registries
/// before the run request, so a builder whose registry has never seen
/// the blob can still build. Exercised directly against two real
/// registries — the source has the blob, the destination doesn't.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_transfer_copies_the_blob_to_the_builder_registry() {
    let (entry_port, _entry_catalog, entry_shutdown, _d1) = start_registry().await;
    let (builder_port, _builder_catalog, builder_shutdown, _d2) = start_registry().await;
    let digest = upload_trivial_context(entry_port).await;

    let client = reqwest::Client::new();
    reliaburger::bun::build_runner::transfer_context_to_builder(
        &client,
        "http",
        entry_port,
        &format!("127.0.0.1:{builder_port}"),
        &digest,
        256 * 1024 * 1024,
        None,
    )
    .await
    .expect("transfer should succeed");

    // The builder registry now serves the blob.
    let url = reliaburger::pickle::build::context_download_url("http", builder_port, &digest);
    let response = reqwest::get(&url).await.unwrap();
    assert_eq!(response.status().as_u16(), 200, "blob missing on builder");

    // Transferring again is an idempotent no-op (HEAD short-circuit).
    reliaburger::bun::build_runner::transfer_context_to_builder(
        &client,
        "http",
        entry_port,
        &format!("127.0.0.1:{builder_port}"),
        &digest,
        256 * 1024 * 1024,
        None,
    )
    .await
    .expect("repeat transfer should succeed");

    // A digest nobody holds is an honest error, not a silent success.
    let missing = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    let err = reliaburger::bun::build_runner::transfer_context_to_builder(
        &client,
        "http",
        entry_port,
        &format!("127.0.0.1:{builder_port}"),
        missing,
        256 * 1024 * 1024,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("not found"), "{err}");

    entry_shutdown.cancel();
    builder_shutdown.cancel();
}

/// D18: a failing builder no longer fails the build outright — the
/// submit path tries the next capable peer. The first mock builder
/// refuses every run; the second accepts, and the delegated status
/// read proxies through to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_failure_retries_on_another_builder() {
    assert!(
        !buildah_present(),
        "this delegation test requires a host without Buildah"
    );
    let (registry_port, _catalog, registry_shutdown, _dir) = start_registry().await;
    let digest = upload_trivial_context(registry_port).await;

    let (bad_addr, bad_shutdown) = start_mock_builder("bad-builder", true).await;
    let (good_addr, good_shutdown) = start_mock_builder("good-builder", false).await;

    let harness = Harness::start(HarnessOptions {
        node_name: Some("entry".to_string()),
        membership: Some(vec![
            NodeMembershipInfo {
                node_id: reliaburger::meat::NodeId("bad-builder".to_string()),
                address: bad_addr,
                api_advertised: true,
                jobs: None,
                ingress: None,
            },
            NodeMembershipInfo {
                node_id: reliaburger::meat::NodeId("good-builder".to_string()),
                address: good_addr,
                api_advertised: true,
                jobs: None,
                ingress: None,
            },
        ]),
        registry_port,
        ..Default::default()
    })
    .await;

    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "hello",
            "context_digest": digest,
            "spec": { "context": ".", "destination": "pickle://hello:v1" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202, "delegation should retry");
    let body: serde_json::Value = response.json().await.unwrap();
    let build_id = body["build_id"].as_u64().unwrap();

    // The delegated status read proxies to the good builder's record.
    let status: serde_json::Value =
        reqwest::get(format!("{}/v1/build/{build_id}", harness.base_url))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(status["status"], "completed", "{status}");

    registry_shutdown.cancel();
    bad_shutdown.cancel();
    good_shutdown.cancel();
}

// --- Which architectures a build targets (#3376) ---

/// The `platform` list each build a [`mock_peer`] was handed named.
type BuiltPlatforms = Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

/// A peer that reports `architecture`, and whether it has Buildah, and
/// records what each build it is handed targets.
async fn mock_peer(
    name: &str,
    architecture: &str,
    buildah: bool,
    built: &BuiltPlatforms,
) -> (NodeMembershipInfo, CancellationToken) {
    let built = Arc::clone(built);
    let app = capabilities_route(name, architecture, buildah).route(
        "/v1/build/run",
        axum::routing::post(move |body: axum::Json<serde_json::Value>| async move {
            built.lock().unwrap().push(body["spec"]["platform"].clone());
            (
                axum::http::StatusCode::ACCEPTED,
                axum::Json(serde_json::json!({ "build_id": 7 })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
            .await
            .ok();
    });
    (member(name, address), shutdown)
}

fn member(name: &str, address: std::net::SocketAddr) -> NodeMembershipInfo {
    NodeMembershipInfo {
        node_id: reliaburger::meat::NodeId(name.to_string()),
        address,
        api_advertised: true,
        jobs: None,
        ingress: None,
    }
}

/// An address every connection to is refused. Port 1 is below every
/// ephemeral range, so no parallel test can be handed it, as it could a port
/// bound and dropped (#3394).
fn refused_address() -> std::net::SocketAddr {
    std::net::SocketAddr::from(([127, 0, 0, 1], 1))
}

/// Submit a build to a cluster of one node per architecture in
/// `architectures`, plus the `silent` members (alive to gossip, but not
/// answering) and the `down` ones. The first node takes the request and has
/// no Buildah; the second builds. Returns the submit's answer and the
/// `platform` list the builder was handed.
async fn submit_to_cluster_of(
    architectures: &[&str],
    silent: &[&str],
    down: &[&str],
    platform: Option<&[&str]>,
) -> (serde_json::Value, serde_json::Value) {
    assert!(
        !buildah_present(),
        "this delegation test requires a host without Buildah"
    );
    let (registry_port, _catalog, registry_shutdown, _dir) = start_registry().await;
    let digest = upload_trivial_context(registry_port).await;
    let built = BuiltPlatforms::default();
    let (own, peers) = architectures.split_first().unwrap();
    let mut membership = Vec::new();
    let mut shutdowns = vec![registry_shutdown];
    for (index, architecture) in peers.iter().enumerate() {
        let name = format!("node-{}", index + 2);
        let (peer, shutdown) = mock_peer(&name, architecture, index == 0, &built).await;
        membership.push(peer);
        shutdowns.push(shutdown);
    }
    let refused = refused_address();
    membership.extend(silent.iter().map(|name| member(name, refused)));
    let harness = Harness::start(HarnessOptions {
        node_name: Some("node-1".to_string()),
        architecture: own.to_string(),
        membership: Some(membership),
        down: down.iter().map(|name| member(name, refused)).collect(),
        registry_port,
        ..Default::default()
    })
    .await;

    let mut spec = serde_json::json!({ "context": ".", "destination": "pickle://hello:v1" });
    if let Some(platform) = platform {
        spec["platform"] = serde_json::json!(platform);
    }
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({ "name": "hello", "context_digest": digest, "spec": spec }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202, "submit should accept");
    let answer = response.json().await.unwrap();
    for shutdown in shutdowns {
        shutdown.cancel();
    }
    let built = built.lock().unwrap().clone();
    assert_eq!(built.len(), 1, "one builder takes the build");
    (answer, built[0].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_of_one_architecture_builds_for_it_alone() {
    for (architecture, platform) in [("aarch64", "linux/arm64"), ("x86_64", "linux/amd64")] {
        let nodes = [architecture; 3];
        let (answer, built) = submit_to_cluster_of(&nodes, &[], &[], None).await;
        assert_eq!(built, serde_json::json!([platform]));
        assert_eq!(answer["platforms"], serde_json::json!([platform]));
        assert_eq!(answer["platforms_from"], "cluster");
        assert_eq!(answer["platforms_reason"], "all 3 nodes");
        assert_eq!(answer["build_id"], 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mixed_cluster_builds_for_both_architectures() {
    let (answer, built) =
        submit_to_cluster_of(&["aarch64", "x86_64", "aarch64"], &[], &[], None).await;
    assert_eq!(built, serde_json::json!(["linux/amd64", "linux/arm64"]));
    assert_eq!(answer["platforms_from"], "cluster");
    assert_eq!(answer["platforms_reason"], "1 amd64 node and 2 arm64 nodes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_that_names_platforms_keeps_them() {
    let (answer, built) =
        submit_to_cluster_of(&["aarch64", "aarch64"], &[], &[], Some(&["linux/amd64"])).await;
    assert_eq!(built, serde_json::json!(["linux/amd64"]));
    assert_eq!(answer["platforms"], serde_json::json!(["linux/amd64"]));
    assert_eq!(answer["platforms_from"], "config");
    assert_eq!(answer["platforms_reason"], "named in the config");
}

/// A node that joined but doesn't answer could be either architecture, so
/// the build covers both and says which node made it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_has_not_said_its_architecture_makes_the_build_cover_both() {
    let (answer, built) =
        submit_to_cluster_of(&["aarch64", "aarch64"], &["node-3"], &[], None).await;
    assert_eq!(built, serde_json::json!(["linux/amd64", "linux/arm64"]));
    assert_eq!(answer["platforms_from"], "fallback");
    let reason = answer["platforms_reason"].as_str().unwrap();
    assert!(reason.contains("node-3"), "{reason}");
}

/// Gossip drops a dead node from the live list, but it may come back and be
/// given the image, so it isn't left out in silence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_is_down_makes_the_build_cover_both() {
    let (answer, built) =
        submit_to_cluster_of(&["aarch64", "aarch64"], &[], &["node-3"], None).await;
    assert_eq!(built, serde_json::json!(["linux/amd64", "linux/arm64"]));
    assert_eq!(answer["platforms_from"], "fallback");
    let reason = answer["platforms_reason"].as_str().unwrap();
    assert!(reason.contains("node-3 is down"), "{reason}");
}

// --- Which node builds (#3442) ---

/// Submit a build to `node-1`, which has no Buildah, in a cluster with
/// `peers` and the `down` node. Returns the status and the answer.
async fn submit_without_local_buildah(
    peers: &[NodeMembershipInfo],
    down: &[NodeMembershipInfo],
) -> (u16, serde_json::Value) {
    assert!(
        !buildah_present(),
        "this delegation test requires a host without Buildah"
    );
    let (registry_port, _catalog, registry_shutdown, _dir) = start_registry().await;
    let digest = upload_trivial_context(registry_port).await;
    let harness = Harness::start(HarnessOptions {
        node_name: Some("node-1".to_string()),
        architecture: "aarch64".to_string(),
        membership: Some(peers.to_vec()),
        down: down.to_vec(),
        registry_port,
        ..Default::default()
    })
    .await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "hello",
            "context_digest": digest,
            "spec": { "context": ".", "destination": "pickle://hello:v1" },
        }))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    registry_shutdown.cancel();
    (status, response.json().await.unwrap())
}

/// Nodes send their state reports to the leader alone, so a follower has
/// none to read: it asks the other nodes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_without_buildah_hands_the_build_to_a_peer_that_has_it() {
    let built = BuiltPlatforms::default();
    let (plain, _plain) = mock_peer("node-2", "aarch64", false, &built).await;
    let (builder, _builder) = mock_peer("node-3", "aarch64", true, &built).await;
    let (status, answer) = submit_without_local_buildah(&[plain, builder], &[]).await;
    assert_eq!(status, 202, "{answer}");
    assert_eq!(answer["platforms_reason"], "all 3 nodes");
    assert_eq!(built.lock().unwrap().len(), 1, "node-3 takes the build");
}

/// Every node answered and none can build: the message says so, and blames
/// nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_where_every_node_lacks_buildah_says_so() {
    let built = BuiltPlatforms::default();
    let (plain, _plain) = mock_peer("node-2", "aarch64", false, &built).await;
    let (status, answer) = submit_without_local_buildah(&[plain], &[]).await;
    assert_eq!(status, 503);
    let error = answer["error"].as_str().unwrap();
    assert!(
        error.starts_with("no builder available: no node in this cluster has Buildah on its PATH."),
        "{error}"
    );
    assert!(!error.contains("node-2"), "{error}");
}

/// A node that didn't answer, or is down, may be the one with Buildah.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_did_not_answer_is_named_when_no_other_can_build() {
    let built = BuiltPlatforms::default();
    let (plain, _plain) = mock_peer("node-2", "aarch64", false, &built).await;
    let silent = member("node-3", refused_address());
    let down = member("node-4", refused_address());
    let (status, answer) = submit_without_local_buildah(&[plain, silent], &[down]).await;
    assert_eq!(status, 503);
    let error = answer["error"].as_str().unwrap();
    assert!(error.starts_with("no builder available: "), "{error}");
    assert!(error.contains("node-3 and node-4 didn't answer"), "{error}");
    assert!(!error.contains("node-2"), "{error}");
    assert!(error.contains("docker push <node>:5050/"), "{error}");
}

/// Send a build to `endpoint` on a lone node whose Buildah is `script`,
/// waited on for `deadline`. Returns the status, the answer and the node,
/// which the caller keeps while a build runs.
#[cfg(unix)]
async fn submit_to_a_node_whose_builder_is(
    endpoint: &str,
    script: &str,
    deadline: Duration,
) -> (u16, serde_json::Value, Harness) {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("buildah");
    std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut settings = isolated_build_settings(&directory.path().join("storage"));
    settings.probe = reliaburger::bun::build_runner::BuildahProbe { program, deadline };

    let (registry_port, _catalog, registry_shutdown, _dir) = start_registry().await;
    let digest = upload_trivial_context(registry_port).await;
    let harness = Harness::start(HarnessOptions {
        node_name: Some("node-1".to_string()),
        architecture: "aarch64".to_string(),
        registry_port,
        build_settings: Some(settings),
        ..Default::default()
    })
    .await;
    let response = reqwest::Client::new()
        .post(format!("{}{endpoint}", harness.base_url))
        .bearer_auth(TEST_SERVICE_TOKEN)
        .json(&serde_json::json!({
            "name": "hello",
            "context_digest": digest,
            "spec": { "context": ".", "destination": "pickle://hello:v1" },
        }))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let answer: serde_json::Value = response.json().await.unwrap();
    if let Some(build_id) = answer["build_id"].as_u64() {
        // Let the build end before its registry and its storage go.
        let url = format!("{}/v1/build/{build_id}", harness.base_url);
        for _ in 0..600 {
            let state: serde_json::Value = reqwest::get(&url).await.unwrap().json().await.unwrap();
            if state["status"] != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    registry_shutdown.cancel();
    (status, answer, harness)
}

/// A busy node with a cold disk takes seconds to start its first Buildah.
/// The node that was asked for a build waits for it: two merge-queue runs
/// gave it 3 s, and were told that no node had Buildah.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builder_that_answers_after_four_seconds_still_gets_the_build() {
    let (status, answer, _node) = submit_to_a_node_whose_builder_is(
        "/v1/build",
        "sleep 4",
        reliaburger::bun::build_runner::BUILD_REQUEST_PROBE_TIMEOUT,
    )
    .await;
    assert_eq!(status, 202, "{answer}");
}

/// Not answering in time isn't the same as not being there, and the error
/// mustn't send anyone off to install what they already have.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builder_that_never_answers_is_not_called_missing() {
    let never = "exec sleep 30";
    let (status, answer, _node) =
        submit_to_a_node_whose_builder_is("/v1/build", never, Duration::from_secs(1)).await;
    assert_eq!(status, 503, "{answer}");
    assert_eq!(
        answer["error"],
        "no builder available: Buildah on this node didn't answer within 1 s, and no other \
         node that answered has it. Try again"
    );

    // The node a build was handed to says the same of itself.
    let (status, answer, _node) =
        submit_to_a_node_whose_builder_is("/v1/build/run", never, Duration::from_secs(1)).await;
    assert_eq!(status, 503, "{answer}");
    assert_eq!(
        answer["error"],
        "buildah on this node didn't answer within 1 s"
    );
}

/// JOB4: with a council, build records live in the Raft state machine.
/// A new API process (a restarted node) still serves them, and the id
/// counter keeps climbing — ids are never reused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_records_survive_an_api_restart_and_ids_stay_monotonic() {
    let council = single_node_leader().await;

    let first = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("n1".to_string()),
        ..Default::default()
    })
    .await;
    let track = serde_json::json!({
        "op": "register",
        "record": {
            "name": "app",
            "runner_node": "some-other-node",
            "state": { "status": "running" },
            "created_at_epoch_secs": reliaburger::meat::batch_ids::epoch_now_secs(),
        },
    });
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build/track", first.base_url))
        .bearer_auth(TEST_SERVICE_TOKEN)
        .json(&track)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    let first_id = body["build_id"].as_u64().unwrap();
    drop(first);

    // A fresh process over the same council: the record is still there…
    let second = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("n1".to_string()),
        ..Default::default()
    })
    .await;
    let status: serde_json::Value =
        reqwest::get(format!("{}/v1/build/{first_id}", second.base_url))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(status["status"], "running", "{status}");

    // …and a new registration gets a *new* id.
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build/track", second.base_url))
        .bearer_auth(TEST_SERVICE_TOKEN)
        .json(&track)
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["build_id"].as_u64().unwrap(), first_id + 1);
}

/// JOB4: a `Running` record whose runner is this node, with no live
/// runner task, means the node restarted mid-build. Reading its status
/// terminates it honestly instead of reporting `Running` forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_build_reports_an_honest_failure() {
    let council = single_node_leader().await;
    let response = council
        .write(reliaburger::council::types::RaftRequest::BuildRegister {
            build: reliaburger::bun::build_runner::BuildRecord {
                name: "app".to_string(),
                runner_node: Some("n1".to_string()),
                state: reliaburger::bun::build_runner::BuildState::Running,
                created_at_epoch_secs: reliaburger::meat::batch_ids::epoch_now_secs(),
                repository: None,
            },
        })
        .await
        .unwrap();
    let build_id = match response {
        reliaburger::council::types::CouncilResponse::BuildRegistered { build_id } => build_id,
        other => panic!("unexpected response: {other:?}"),
    };

    // The harness is "n1 after a restart": no live runner task.
    let harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("n1".to_string()),
        ..Default::default()
    })
    .await;
    let status: serde_json::Value =
        reqwest::get(format!("{}/v1/build/{build_id}", harness.base_url))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(status["status"], "failed", "{status}");
    assert!(
        status["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("restarted"),
        "{status}"
    );

    // The honest failure is durable, not a transient answer.
    let record = council
        .desired_state()
        .await
        .build_state
        .get(build_id)
        .cloned()
        .unwrap();
    assert!(matches!(
        record.state,
        reliaburger::bun::build_runner::BuildState::Failed { .. }
    ));
}

/// JOB6 residue: the CLI's build wait is bounded — a build stuck in
/// `Running` (its runner is another node here, so no honest-failure
/// rewrite fires) ends the wait with an error carrying the last state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_build_wait_times_out_with_the_last_known_state() {
    let council = single_node_leader().await;
    let response = council
        .write(reliaburger::council::types::RaftRequest::BuildRegister {
            build: reliaburger::bun::build_runner::BuildRecord {
                name: "stuck".to_string(),
                runner_node: Some("somewhere-else".to_string()),
                state: reliaburger::bun::build_runner::BuildState::Running,
                created_at_epoch_secs: reliaburger::meat::batch_ids::epoch_now_secs(),
                repository: None,
            },
        })
        .await
        .unwrap();
    let build_id = match response {
        reliaburger::council::types::CouncilResponse::BuildRegistered { build_id } => build_id,
        other => panic!("unexpected response: {other:?}"),
    };

    let harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("n1".to_string()),
        ..Default::default()
    })
    .await;
    let client = reliaburger::relish::client::BunClient::new(&harness.base_url);
    let err =
        reliaburger::relish::commands::wait_for_build(&client, build_id, Duration::from_secs(2))
            .await
            .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("timed out"), "{message}");
    assert!(message.contains("running"), "{message}");
}

/// Build settings with Buildah storage of the test's own, so a test can check
/// what a build left behind and parallel tests never prune each other.
fn isolated_build_settings(dir: &std::path::Path) -> reliaburger::bun::build_runner::BuildSettings {
    reliaburger::bun::build_runner::BuildSettings::new(600, dir, 1024 * 1024 * 1024)
}

/// Run `buildah <args>` against `settings`' storage and return stdout.
fn buildah_output(
    settings: &reliaburger::bun::build_runner::BuildSettings,
    args: &[&str],
) -> String {
    let output = std::process::Command::new("buildah")
        .arg("--root")
        .arg(&settings.storage.root)
        .arg("--runroot")
        .arg(&settings.storage.runroot)
        .args(["--storage-driver", "vfs"])
        .args(args)
        .output()
        .expect("buildah runs");
    assert!(
        output.status.success(),
        "buildah {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Roadmap (Phase 12): a real build — context blob in a real registry,
/// buildah bud + push, manifest lands in the catalog — through the
/// async submit/poll API. Lima only (`RELIABURGER_BUILDAH_TESTS=1`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Buildah and RELIABURGER_BUILDAH_TESTS=1; run with make test-linux"]
async fn buildah_build_lands_in_the_catalog() {
    assert!(
        std::env::var("RELIABURGER_BUILDAH_TESTS").is_ok(),
        "set RELIABURGER_BUILDAH_TESTS=1 after installing Buildah"
    );

    let (registry_port, catalog, registry_shutdown, _dir) = start_registry().await;
    let digest = upload_trivial_context(registry_port).await;
    let storage = tempfile::tempdir().unwrap();
    let settings = isolated_build_settings(storage.path());

    // Buildah is present on this host, so the submit runs locally.
    let harness = Harness::start(HarnessOptions {
        node_name: Some("builder".to_string()),
        registry_port,
        pickle_catalog: Some(Arc::clone(&catalog)),
        build_settings: Some(settings.clone()),
        ..Default::default()
    })
    .await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "hello",
            "context_digest": digest,
            // A path only the client has: the node builds what was uploaded.
            "spec": { "context": "/only/on/the/client", "destination": "pickle://hello:v1" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202, "submit should accept");
    let body: serde_json::Value = response.json().await.unwrap();
    let build_id = body["build_id"].as_u64().unwrap();

    // Poll to a terminal state.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        let status: serde_json::Value =
            reqwest::get(format!("{}/v1/build/{build_id}", harness.base_url))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        match status["status"].as_str() {
            Some("completed") => break,
            Some("failed") => panic!("build failed: {status}"),
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "build did not finish: {status}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    // The spec names no platform and this node doesn't say its architecture,
    // so the build covers both. The tag must name an index over them, and
    // each platform manifest must be catalogued by digest, so a node of
    // either architecture can pull it.
    let catalog = catalog.read().await;
    let index = catalog
        .get_manifest_by_tag("hello", "v1")
        .expect("built image missing from the catalog");
    assert!(
        index.is_index(),
        "a two-platform build must land as an index"
    );
    assert_eq!(index.layers.len(), 2, "one manifest per platform");
    for platform in &index.layers {
        let manifest = catalog
            .get_repository_manifest("hello", platform.digest.as_str())
            .unwrap_or_else(|| panic!("platform manifest {} not catalogued", platform.digest));
        assert!(!manifest.is_index());
    }

    // Nothing the build made stays in Buildah's storage: no containers and,
    // as a `FROM scratch` build has no base image to cache, no images.
    assert_eq!(buildah_output(&settings, &["containers", "-q"]).trim(), "");
    assert_eq!(buildah_output(&settings, &["images", "-q"]).trim(), "");

    registry_shutdown.cancel();
}

/// Roadmap (12b.3 IMG2/IMG3/JOB7): a real build under `require_signatures`
/// signs with the persistent build signer, and the pushed manifest carries a
/// signature that passes the deploy-time check (build-sign → deploy-verify
/// round-trip). Lima only (`RELIABURGER_BUILDAH_TESTS=1`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Buildah and RELIABURGER_BUILDAH_TESTS=1; run with make test-linux"]
async fn buildah_build_signs_and_the_signature_verifies_on_deploy() {
    assert!(
        std::env::var("RELIABURGER_BUILDAH_TESTS").is_ok(),
        "set RELIABURGER_BUILDAH_TESTS=1 after installing Buildah"
    );

    let council = single_node_leader_with_security().await;
    let (registry_port, catalog, registry_shutdown, _dir) =
        start_registry_with_council(Some(Arc::clone(&council))).await;
    let digest = upload_trivial_context(registry_port).await;

    let root_ca_der = council
        .security_state()
        .await
        .active_ca(reliaburger::sesame::types::CaRole::Root)
        .map(|ca| ca.certificate_der.clone())
        .expect("root CA present");

    let storage = tempfile::tempdir().unwrap();
    let harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("builder".to_string()),
        registry_port,
        pickle_catalog: Some(Arc::clone(&catalog)),
        require_signatures: true,
        build_settings: Some(isolated_build_settings(storage.path())),
        ..Default::default()
    })
    .await;

    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "hello",
            "context_digest": digest,
            "spec": { "context": ".", "destination": "pickle://hello:v1" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202, "submit should accept");
    let build_id = response.json::<serde_json::Value>().await.unwrap()["build_id"]
        .as_u64()
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        let status: serde_json::Value =
            reqwest::get(format!("{}/v1/build/{build_id}", harness.base_url))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        match status["status"].as_str() {
            // Completed only counts under require_signatures once signing
            // succeeded (JOB7) — so reaching Completed already proves signing.
            Some("completed") => break,
            Some("failed") => panic!("build failed: {status}"),
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "build did not finish: {status}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    // The index the tag names, and each platform manifest, carry a
    // signature that verifies under the deploy-time trust policy and the
    // cluster root CA.
    let authoritative = council.manifest_catalog().await;
    let index = authoritative
        .get_manifest_by_tag("hello", "v1")
        .cloned()
        .expect("built image missing from the authoritative catalog");
    let mut signed = vec![index.clone()];
    for platform in &index.layers {
        signed.push(
            authoritative
                .get_repository_manifest("hello", platform.digest.as_str())
                .cloned()
                .expect("platform manifest missing from the authoritative catalog"),
        );
    }
    assert_eq!(signed.len(), 3, "the index and two platform manifests");
    for manifest in signed {
        let signature = manifest
            .signature
            .unwrap_or_else(|| panic!("{} must carry a signature", manifest.digest));
        reliaburger::pickle::signing::verify_signature(
            &signature,
            &manifest.digest,
            &reliaburger::config::node::TrustPolicySection {
                require_signatures: true,
                keys: vec![],
                ..Default::default()
            },
            std::slice::from_ref(&root_ca_der),
            None,
        )
        .expect("the build signature must verify on deploy");
    }

    registry_shutdown.cancel();
}

/// The OCI name of this host's architecture, as a platform in an index names it.
fn host_oci_architecture() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => panic!("no OCI platform for host architecture {other}"),
    }
}

/// Submit `spec` as the build `hello`, wait for it and return the submit's
/// answer with how long the build took.
async fn build_and_time(
    harness: &Harness,
    context_digest: &str,
    spec: serde_json::Value,
) -> (serde_json::Value, Duration) {
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "hello", "context_digest": context_digest, "spec": spec,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202, "submit should accept");
    let accepted: serde_json::Value = response.json().await.unwrap();
    loop {
        let url = format!("{}/v1/build/{}", harness.base_url, accepted["build_id"]);
        let status: serde_json::Value = reqwest::get(url).await.unwrap().json().await.unwrap();
        match status["status"].as_str() {
            Some("completed") => return (accepted, started.elapsed()),
            Some("failed") => panic!("build failed: {status}"),
            _ => {}
        }
        assert!(
            started.elapsed() < Duration::from_secs(600),
            "build did not finish: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// #3376: a real build on a cluster of one architecture lands as one signed
/// image, not an index. The same tag is built for both architectures first,
/// as every build was before, so this also shows that the change of shape
/// leaves nothing of the old manifest list in Buildah's storage. It prints
/// how long each took.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Buildah and RELIABURGER_BUILDAH_TESTS=1; run with make test-linux"]
async fn a_buildah_build_for_one_architecture_lands_as_one_signed_image() {
    assert!(
        std::env::var("RELIABURGER_BUILDAH_TESTS").is_ok(),
        "set RELIABURGER_BUILDAH_TESTS=1 after installing Buildah"
    );
    let council = single_node_leader_with_security().await;
    let (registry_port, catalog, registry_shutdown, _dir) =
        start_registry_with_council(Some(Arc::clone(&council))).await;
    let digest = upload_trivial_context(registry_port).await;
    let root_ca_der = council
        .security_state()
        .await
        .active_ca(reliaburger::sesame::types::CaRole::Root)
        .map(|ca| ca.certificate_der.clone())
        .expect("root CA present");
    let storage = tempfile::tempdir().unwrap();
    let settings = isolated_build_settings(storage.path());
    let harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        // The council's only seat: this is a cluster of one node.
        node_name: Some("node-1".to_string()),
        architecture: std::env::consts::ARCH.to_string(),
        registry_port,
        pickle_catalog: Some(catalog),
        require_signatures: true,
        build_settings: Some(settings.clone()),
        ..Default::default()
    })
    .await;

    let spec = serde_json::json!({ "context": ".", "destination": "pickle://hello:v1" });
    let mut both = spec.clone();
    both["platform"] = serde_json::json!(["linux/amd64", "linux/arm64"]);
    // Once untimed, so the first timed build doesn't pay to set up storage.
    build_and_time(&harness, &digest, both.clone()).await;
    let (_, before) = build_and_time(&harness, &digest, both).await;
    let index = council.manifest_catalog().await;
    assert!(index.get_manifest_by_tag("hello", "v1").unwrap().is_index());

    let (accepted, after) = build_and_time(&harness, &digest, spec).await;
    let own = format!("linux/{}", host_oci_architecture());
    println!("BUILD TIME before, linux/amd64 + linux/arm64: {before:.2?}");
    println!("BUILD TIME after, {own} alone: {after:.2?}");
    assert_eq!(accepted["platforms"], serde_json::json!([own]));
    assert_eq!(accepted["platforms_reason"], "the only node");

    let authoritative = council.manifest_catalog().await;
    let image = authoritative.get_manifest_by_tag("hello", "v1").unwrap();
    assert!(!image.is_index(), "one platform is one image");
    reliaburger::pickle::signing::verify_signature(
        image.signature.as_ref().expect("the image is signed"),
        &image.digest,
        &reliaburger::config::node::TrustPolicySection {
            require_signatures: true,
            keys: vec![],
            ..Default::default()
        },
        std::slice::from_ref(&root_ca_der),
        None,
    )
    .expect("the build signature must verify on deploy");
    assert_eq!(buildah_output(&settings, &["containers", "-q"]).trim(), "");
    assert_eq!(buildah_output(&settings, &["images", "-q"]).trim(), "");

    registry_shutdown.cancel();
}

/// #3377: `relish apply --build` with a real Buildah. The manifest names one
/// tag throughout; each run builds it, pushes it and binds the app to the
/// digest that was pushed, so a changed page is a new spec. A Dockerfile
/// that fails applies nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Buildah and RELIABURGER_BUILDAH_TESTS=1; run with make test-linux"]
async fn apply_build_rolls_a_changed_image_out_under_the_same_tag() {
    use reliaburger::meat::AppId;
    use reliaburger::relish::OutputFormat::Json;
    use reliaburger::relish::apply_build::{ApplyData, Stage, build_and_apply};
    use reliaburger::relish::{client::BunClient, manifest::ManifestSource};

    assert!(
        std::env::var("RELIABURGER_BUILDAH_TESTS").is_ok(),
        "set RELIABURGER_BUILDAH_TESTS=1 after installing Buildah"
    );
    let council = single_node_leader_with_security().await;
    let (registry_port, catalog, registry_shutdown, _dir) =
        start_registry_with_council(Some(Arc::clone(&council))).await;
    let storage = tempfile::tempdir().unwrap();
    let harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("node-1".to_string()),
        architecture: std::env::consts::ARCH.to_string(),
        registry_port,
        pickle_catalog: Some(catalog),
        build_settings: Some(isolated_build_settings(storage.path())),
        binder: Some(reliaburger::pickle::binding::ImageBinder::with_upstream(
            // Never asked: the catalogue holds the tag.
            Arc::new(reliaburger::pickle::upstream::OciUpstream::new(
                Default::default(),
            )),
        )),
        ..Default::default()
    })
    .await;
    let client = BunClient::new_with_token(&harness.base_url, None).with_service_endpoints(
        reliaburger::bun::capabilities::ServiceEndpoints {
            registry: Some(format!("http://127.0.0.1:{registry_port}")),
            ..Default::default()
        },
    );

    let directory = tempfile::tempdir().unwrap();
    let context = directory.path().join("web");
    std::fs::create_dir(&context).unwrap();
    let write = |name: &str, text: &str| std::fs::write(context.join(name), text).unwrap();
    write("Dockerfile", "FROM scratch\nCOPY page /page\n");
    let manifest = directory.path().join("app.toml");
    std::fs::write(
        &manifest,
        "[build.web]\ncontext = \"web\"\ndestination = \"pickle://web:dev\"\n\
         [app.web]\nimage = \"web:dev\"\n",
    )
    .unwrap();
    let source = ManifestSource::File(manifest);
    let web = AppId::new("web", "default");

    let mut specs = Vec::new();
    for page in ["one", "two"] {
        write("page", page);
        let data = build_and_apply(&source, Json, None, &client).await.unwrap();
        let ApplyData::Applied(data) = data else {
            panic!("nothing was asked to wait: {data:?}");
        };
        assert_eq!(data.stages.reached, Stage::Apply);
        assert_eq!(data.stages.image_count, 1);
        let pushed = council.manifest_catalog().await;
        let pushed = pushed.get_manifest_by_tag("web", "dev").unwrap();
        let spec = council.desired_state().await.apps[&web].clone();
        assert_eq!(
            spec.image,
            Some(format!("web:dev@{}", pushed.digest.as_str())),
            "the app runs what this build pushed"
        );
        specs.push(spec);
    }
    assert_ne!(specs[0], specs[1], "a changed page is a new spec");

    write("Dockerfile", "FROM scratch\nCOPY missing /page\n");
    let stopped = build_and_apply(&source, Json, None, &client)
        .await
        .unwrap_err();
    let stages = stopped.stages.expect("the build started");
    assert_eq!(stages.reached, Stage::Build);
    let output = stages.first_failure.unwrap().output.unwrap();
    assert!(
        output.lines().iter().any(|line| line.contains("missing")),
        "{output:?}"
    );
    let after = council.desired_state().await.apps[&web].clone();
    assert_eq!(after, specs[1], "a failed build leaves the app alone");

    registry_shutdown.cancel();
}

/// #3377: `relish apply --build --wait` from an edit to a ready app, with a
/// real Buildah and runc on a standalone node. Built again with nothing
/// changed, the image has a new digest all the same (its config records when
/// it was built), so the app rolls out again: the answer says so, and it
/// ends ready.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root, runc, Buildah, static /usr/bin/busybox, RELIABURGER_BUILDAH_TESTS=1 and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
async fn an_unchanged_page_built_again_still_ends_ready() {
    use reliaburger::grill::ImageStore;
    use reliaburger::grill::runc::RuncGrill;
    use reliaburger::relish::OutputFormat::Json;
    use reliaburger::relish::apply_build::{ApplyData, Stage, Wait, build_and_apply};
    use reliaburger::relish::{client::BunClient, manifest::ManifestSource};

    assert!(
        std::env::var("RELIABURGER_BUILDAH_TESTS").is_ok()
            && std::env::var("RELIABURGER_RUNC_TESTS").is_ok(),
        "set RELIABURGER_BUILDAH_TESTS=1 and RELIABURGER_RUNC_TESTS=1 on a host with Buildah and runc"
    );
    assert!(nix::unistd::geteuid().is_root(), "runc needs root");

    let (registry_port, catalog, registry_shutdown, registry_dir) = start_registry().await;
    let root = runc_residue::RuncRoot::new();
    let images = ImageStore::new(root.path().join("images"));
    images.set_cluster_source(Arc::new(reliaburger::pickle::p2p::ClusterSource {
        state: registry_state(registry_dir.path(), Arc::clone(&catalog), None),
        members: None,
        registry_port,
        peer_scheme: "http".to_string(),
        concurrency: 4,
        client: reliaburger::cluster::ClusterHttp::plaintext_with_client(reqwest::Client::new()),
        upstream: None,
        pull_through: false,
        cache_recheck_secs: 0,
        fill_locks: Default::default(),
    }));
    let runtime = RuncGrill::new(
        root.path().join("bundles"),
        images,
        false,
        root.path().join("state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap();
    let storage = tempfile::tempdir().unwrap();
    let harness = Harness::start_on(
        runtime,
        HarnessOptions {
            node_name: Some("node-1".to_string()),
            architecture: std::env::consts::ARCH.to_string(),
            registry_port,
            pickle_catalog: Some(catalog),
            build_settings: Some(isolated_build_settings(storage.path())),
            binder: Some(reliaburger::pickle::binding::ImageBinder::with_upstream(
                // Never asked: the catalogue holds the tag.
                Arc::new(reliaburger::pickle::upstream::OciUpstream::new(
                    Default::default(),
                )),
            )),
            ..Default::default()
        },
    )
    .await;
    let client = BunClient::new_with_token(&harness.base_url, None).with_service_endpoints(
        reliaburger::bun::capabilities::ServiceEndpoints {
            registry: Some(format!("http://127.0.0.1:{registry_port}")),
            ..Default::default()
        },
    );

    let directory = tempfile::tempdir().unwrap();
    let context = directory.path().join("web");
    std::fs::create_dir(&context).unwrap();
    std::fs::copy("/usr/bin/busybox", context.join("busybox")).unwrap();
    std::fs::write(context.join("Dockerfile"), "FROM scratch\nCOPY busybox /\n").unwrap();
    let manifest = directory.path().join("app.toml");
    // PID 1 has no default handler for SIGTERM, so a bare `sleep` would sit
    // out the rollout's whole grace period.
    std::fs::write(
        &manifest,
        "[build.rbtest-rebuilt]\ncontext = \"web\"\ndestination = \"pickle://rebuilt:dev\"\n\
         [app.rbtest-rebuilt]\nimage = \"rebuilt:dev\"\n\
         command = [\"/busybox\", \"sh\", \"-c\", \
         \"trap 'exit 0' TERM; /busybox sleep 600 & wait\"]\n",
    )
    .unwrap();
    let source = ManifestSource::File(manifest);
    let wait = Wait {
        timeout: Some(Duration::from_secs(120)),
        poll: Duration::from_millis(500),
    };
    for rolls_out in [0, 1] {
        let data = build_and_apply(&source, Json, Some(wait), &client)
            .await
            .unwrap();
        let ApplyData::Waited(data) = data else {
            panic!("it was asked to wait: {data:?}");
        };
        assert!(data.ready, "{data:?}");
        let stages = data.stages.unwrap();
        assert_eq!(stages.reached, Stage::Wait);
        assert_eq!(stages.first_failure, None);
        assert_eq!(stages.rolling_out_count, rolls_out, "{stages:?}");
    }

    // A step that says why it failed on stdout, as compilers do.
    std::fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY busybox /\n\
         RUN [\"/busybox\", \"sh\", \"-c\", \"echo page.ts: type error; echo on stderr >&2; exit 1\"]\n",
    )
    .unwrap();
    let stopped = build_and_apply(&source, Json, Some(wait), &client)
        .await
        .unwrap_err();
    let output = stopped
        .stages
        .unwrap()
        .first_failure
        .unwrap()
        .output
        .unwrap();
    let at = |text: &str| output.lines().iter().rposition(|line| line.contains(text));
    // Buildah relays a step's two streams apart, so their order isn't exact;
    // its own verdict comes last.
    let verdict = at("exit status 1").unwrap_or_else(|| panic!("{output:?}"));
    for printed in ["page.ts: type error", "on stderr"] {
        // Not the `STEP` line, which quotes the command.
        let shown = output.lines().iter().position(|line| line == printed);
        assert!(shown.is_some_and(|line| line < verdict), "{output:?}");
    }

    client.stop("rbtest-rebuilt", "default").await.unwrap();
    registry_shutdown.cancel();
}

/// Mixed architectures (#248): a real two-platform build lands in Pickle as an
/// index over `linux/amd64` and `linux/arm64`, and a node pulls and runs its
/// own platform's image under runc. Only the host's platform carries a
/// runnable binary, and each platform carries a marker naming itself, so the
/// container answering at all, and answering with the host's architecture,
/// shows the node picked the right entry. CI's privileged Linux job runs this
/// on x86_64, which makes it the amd64 half of a mixed cluster; an arm64 host
/// (the Lima VM) checks the other half.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root, runc, Buildah, static /usr/bin/busybox, RELIABURGER_BUILDAH_TESTS=1 and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
async fn a_two_platform_build_runs_the_nodes_own_platform_under_runc() {
    use reliaburger::grill::runc::RuncGrill;
    use reliaburger::grill::{Grill, ImageStore, InstanceId, OciSpec};

    assert!(
        std::env::var("RELIABURGER_BUILDAH_TESTS").is_ok()
            && std::env::var("RELIABURGER_RUNC_TESTS").is_ok(),
        "set RELIABURGER_BUILDAH_TESTS=1 and RELIABURGER_RUNC_TESTS=1 on a host with Buildah and runc"
    );
    assert!(nix::unistd::geteuid().is_root(), "runc needs root");
    let host = host_oci_architecture();

    // `COPY $TARGETARCH/ /` gives each platform its own directory. The host's
    // holds busybox; the other holds only its marker, so running it fails.
    let (registry_port, catalog, registry_shutdown, registry_dir) = start_registry().await;
    let context = tempfile::tempdir().unwrap();
    for architecture in ["amd64", "arm64"] {
        let dir = context.path().join(architecture);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("platform"), architecture).unwrap();
    }
    std::fs::copy(
        "/usr/bin/busybox",
        context.path().join(host).join("busybox"),
    )
    .unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        "FROM scratch\nARG TARGETARCH\nCOPY $TARGETARCH/ /\n",
    )
    .unwrap();
    let tar_bytes = reliaburger::pickle::build::tar_context(context.path()).unwrap();
    let context_digest = reliaburger::pickle::build::digest_of(&tar_bytes);
    let response = reqwest::Client::new()
        .post(reliaburger::pickle::build::context_upload_url(
            "http",
            registry_port,
            &context_digest,
        ))
        .body(tar_bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201, "context upload failed");

    let storage = tempfile::tempdir().unwrap();
    let harness = Harness::start(HarnessOptions {
        node_name: Some("builder".to_string()),
        registry_port,
        pickle_catalog: Some(Arc::clone(&catalog)),
        build_settings: Some(isolated_build_settings(storage.path())),
        ..Default::default()
    })
    .await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/build", harness.base_url))
        .json(&serde_json::json!({
            "name": "mixed",
            "context_digest": context_digest,
            "spec": {
                "context": ".",
                "destination": "pickle://mixed:v1",
                "platform": ["linux/amd64", "linux/arm64"],
            },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 202, "submit should accept");
    let build_id = response.json::<serde_json::Value>().await.unwrap()["build_id"]
        .as_u64()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        let status: serde_json::Value =
            reqwest::get(format!("{}/v1/build/{build_id}", harness.base_url))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        match status["status"].as_str() {
            Some("completed") => break,
            Some("failed") => panic!("build failed: {status}"),
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "build did not finish: {status}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    // Both platforms are in Pickle, under one index.
    let index = catalog
        .read()
        .await
        .get_manifest_by_tag("mixed", "v1")
        .cloned()
        .expect("built image missing from the catalog");
    assert!(
        index.is_index(),
        "a two-platform build must land as an index"
    );
    // Buildah may add an arm64 variant (`linux/arm64/v8`); the node matches
    // on `os/architecture`, so that's what the test compares.
    let mut platforms: Vec<String> = index
        .layers
        .iter()
        .map(|entry| {
            let platform = entry
                .platform
                .as_deref()
                .expect("an index entry records its platform");
            platform.split('/').take(2).collect::<Vec<_>>().join("/")
        })
        .collect();
    platforms.sort();
    assert_eq!(platforms, ["linux/amd64", "linux/arm64"]);

    // The node's runtime shares the registry's blob store and catalogue, as
    // Bun wires it, and resolves `mixed:v1` through Pickle.
    let runtime_root = tempfile::tempdir().unwrap();
    let images = ImageStore::new(runtime_root.path().join("images"));
    images.set_cluster_source(Arc::new(reliaburger::pickle::p2p::ClusterSource {
        state: registry_state(registry_dir.path(), Arc::clone(&catalog), None),
        members: None,
        registry_port,
        peer_scheme: "http".to_string(),
        concurrency: 4,
        client: reliaburger::cluster::ClusterHttp::plaintext_with_client(reqwest::Client::new()),
        upstream: None,
        pull_through: false,
        cache_recheck_secs: 0,
        fill_locks: Default::default(),
    }));
    let runtime = RuncGrill::new(
        runtime_root.path().join("bundles"),
        images,
        false,
        runtime_root.path().join("state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap();
    let id = InstanceId(format!(
        "rbtest-mixed-arch-{}",
        runtime_root
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_start_matches('.')
    ));
    // Released on a panic too, and never taken for a dead test's (#2332).
    let _namespaces = runc_residue::TestNamespaces::instance(&id);
    let mut spec: OciSpec = serde_json::from_value(serde_json::json!({
        "root": {"path": "mixed:v1", "readonly": true},
        "process": {"args": ["/busybox", "sleep", "60"], "env": ["PATH=/"], "cwd": "/", "user": {"uid": 0, "gid": 0}},
        "mounts": [], "linux": {"namespaces": []}
    }))
    .unwrap();
    spec.mounts = reliaburger::grill::oci::standard_mounts();
    spec.linux.namespaces = reliaburger::grill::oci::standard_namespaces(None);

    runtime.create(&id, &spec).await.unwrap();
    runtime.start(&id).await.unwrap();
    let answer = runtime
        .exec(&id, &["/busybox".into(), "cat".into(), "/platform".into()])
        .await;
    runtime.kill(&id).await.unwrap();
    assert_eq!(
        answer
            .expect("the node's own platform must run")
            .output
            .trim(),
        host,
        "the node must run linux/{host} from the index"
    );

    registry_shutdown.cancel();
}

// --- Signing what a build pushed (#331) ---
//
// Only the leader can sign: the build signer's CSR reads the CA through a
// linearised read, and `AttachSignature` is a Raft write. A build that runs
// on a follower asks the leader through `/v1/build/sign`.

/// The CA hierarchy and OIDC config a council needs to sign a build-signer
/// CSR, written through `leader`.
async fn bootstrap_security(leader: &CouncilNode) {
    let wrapping_ikm = b"test-wrapping-material-32bytes!!";
    let hierarchy =
        reliaburger::sesame::ca::generate_ca_hierarchy("test-cluster", wrapping_ikm).unwrap();
    let oidc_config = reliaburger::sesame::oidc::generate_oidc_keypair(
        "https://test.reliaburger.dev",
        wrapping_ikm,
    )
    .unwrap();
    let security_state = reliaburger::sesame::types::SecurityState {
        certificate_authorities: vec![
            reliaburger::sesame::types::CertificateAuthority {
                private_key_wrapped: None,
                ..hierarchy.root.ca
            },
            hierarchy.node.ca,
            hierarchy.workload.ca,
            hierarchy.ingress.ca,
        ],
        age_keypairs: vec![],
        api_tokens: vec![],
        join_tokens: vec![],
        next_serial: 10,
        oidc_signing_config: Some(oidc_config),
        retiring_oidc_keys: Vec::new(),
        crl: reliaburger::sesame::types::Crl::default(),
        secret_seals: std::collections::BTreeMap::new(),
        node_leaves: std::collections::BTreeMap::new(),
        pending_intermediates: Vec::new(),
    };
    leader
        .write(reliaburger::council::types::RaftRequest::SecurityStateInit(
            Box::new(security_state),
        ))
        .await
        .unwrap();
}

/// A two-member council with security bootstrapped: `(leader, follower)`.
async fn two_node_council_with_security() -> (Arc<CouncilNode>, Arc<CouncilNode>) {
    let wrapping_ikm = *b"test-wrapping-material-32bytes!!";
    let router = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    for id in [1u64, 2] {
        let node = CouncilNode::new(
            id,
            stable_council_config(),
            InMemoryRaftNetworkFactory::new(id, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(wrapping_ikm),
        )
        .await
        .unwrap();
        router.register(id, &node).await;
        nodes.push(Arc::new(node));
    }
    let members = BTreeMap::from([
        (
            1u64,
            CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "node-1".to_string()),
        ),
        (
            2u64,
            CouncilNodeInfo::new("127.0.0.1:9002".parse().unwrap(), "node-2".to_string()),
        ),
    ]);
    nodes[0].initialize(members).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let leader_index = loop {
        if nodes[0].is_leader().await {
            break 0;
        }
        if nodes[1].is_leader().await {
            break 1;
        }
        assert!(tokio::time::Instant::now() < deadline, "no leader elected");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let leader = Arc::clone(&nodes[leader_index]);
    let follower = Arc::clone(&nodes[1 - leader_index]);
    bootstrap_security(&leader).await;
    // The follower must know who leads before it can forward.
    while follower.current_leader().await.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the follower never learned the leader"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (leader, follower)
}

/// Record a build through the leader, returning its id.
async fn register_build(
    leader: &CouncilNode,
    state: reliaburger::bun::build_runner::BuildState,
) -> u64 {
    let response = leader
        .write(reliaburger::council::types::RaftRequest::BuildRegister {
            build: reliaburger::bun::build_runner::BuildRecord {
                name: "app".to_string(),
                runner_node: Some("node-2".to_string()),
                state,
                created_at_epoch_secs: reliaburger::meat::batch_ids::epoch_now_secs(),
                repository: None,
            },
        })
        .await
        .unwrap();
    match response {
        reliaburger::council::types::CouncilResponse::BuildRegistered { build_id } => build_id,
        other => panic!("unexpected response: {other:?}"),
    }
}

/// Commit an unsigned manifest to the catalogue, as a push would.
async fn commit_pushed_manifest(leader: &CouncilNode) -> reliaburger::pickle::types::Digest {
    use reliaburger::pickle::types::{Digest, ImageManifest, LayerDescriptor, ManifestCommit};
    let digest = Digest::from_sha256_hex(&"ab".repeat(32));
    let commit = ManifestCommit {
        observed_gc_generation: 0,
        manifest: ImageManifest {
            digest: digest.clone(),
            config: LayerDescriptor {
                digest: Digest::from_sha256_hex(&"cd".repeat(32)),
                size: 512,
                media_type: String::new(),
                platform: None,
            },
            layers: vec![],
            repository: "app".to_string(),
            tags: std::collections::BTreeSet::new(),
            total_size: 512,
            pushed_at: std::time::SystemTime::UNIX_EPOCH,
            pushed_by: 1,
            signature: None,
        },
        tag: "v1".to_string(),
        holder_nodes: std::collections::BTreeSet::from([1]),
    };
    leader
        .write(reliaburger::council::types::RaftRequest::ManifestCommit(
            commit,
        ))
        .await
        .unwrap();
    digest
}

async fn post_build_sign(
    base_url: &str,
    token: Option<&str>,
    body: serde_json::Value,
) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .post(format!("{base_url}/v1/build/sign"))
        .json(&body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().await.unwrap()
}

/// Whether `digest` carries a signature that verifies against the cluster
/// root CA, the way a deploy checks it.
async fn carries_a_verified_signature(
    council: &CouncilNode,
    digest: &reliaburger::pickle::types::Digest,
) -> bool {
    let catalog = council.manifest_catalog().await;
    let Some(signature) = catalog
        .get_manifest_by_tag("app", "v1")
        .filter(|manifest| &manifest.digest == digest)
        .and_then(|manifest| manifest.signature.clone())
    else {
        return false;
    };
    let security = council.security_state().await;
    let root = security
        .active_ca(reliaburger::sesame::types::CaRole::Root)
        .map(|ca| ca.certificate_der.clone())
        .into_iter()
        .collect::<Vec<_>>();
    reliaburger::pickle::signing::verify_signature(
        &signature,
        digest,
        &reliaburger::config::node::TrustPolicySection {
            require_signatures: true,
            keys: vec![],
            ..Default::default()
        },
        root.as_slice(),
        None,
    )
    .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_sign_requires_the_system_principal() {
    let harness = Harness::start(HarnessOptions::default()).await;
    let response = post_build_sign(
        &harness.base_url,
        None,
        serde_json::json!({ "build_id": 1, "namespace": "default", "digests": [] }),
    )
    .await;
    assert_eq!(response.status().as_u16(), 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_leader_signs_what_a_running_build_pushed() {
    let council = single_node_leader_with_security().await;
    let build_id = register_build(
        &council,
        reliaburger::bun::build_runner::BuildState::Running,
    )
    .await;
    let digest = commit_pushed_manifest(&council).await;
    let harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("node-1".to_string()),
        ..Default::default()
    })
    .await;

    let response = post_build_sign(
        &harness.base_url,
        Some(TEST_SERVICE_TOKEN),
        serde_json::json!({
            "build_id": build_id,
            "namespace": "default",
            "digests": [digest.as_str()],
        }),
    )
    .await;
    let status = response.status().as_u16();
    assert_eq!(status, 204, "{:?}", response.text().await);
    assert!(carries_a_verified_signature(&council, &digest).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_leader_refuses_to_sign_for_a_build_that_is_not_running() {
    let council = single_node_leader_with_security().await;
    let finished = register_build(
        &council,
        reliaburger::bun::build_runner::BuildState::Completed {
            image: "app:v1".to_string(),
        },
    )
    .await;
    let digest = commit_pushed_manifest(&council).await;
    let harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&council)),
        node_name: Some("node-1".to_string()),
        ..Default::default()
    })
    .await;

    for build_id in [finished, finished + 100] {
        let response = post_build_sign(
            &harness.base_url,
            Some(TEST_SERVICE_TOKEN),
            serde_json::json!({
                "build_id": build_id,
                "namespace": "default",
                "digests": [digest.as_str()],
            }),
        )
        .await;
        assert_eq!(response.status().as_u16(), 409, "build {build_id}");
    }
    assert!(!carries_a_verified_signature(&council, &digest).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_on_a_follower_is_signed_by_the_leader() {
    let (leader, follower) = two_node_council_with_security().await;
    let leader_id = leader.current_leader().await.unwrap();
    let leader_name = format!("node-{leader_id}");
    let build_id =
        register_build(&leader, reliaburger::bun::build_runner::BuildState::Running).await;
    let digest = commit_pushed_manifest(&leader).await;
    let leader_harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&leader)),
        node_name: Some(leader_name.clone()),
        ..Default::default()
    })
    .await;
    let leader_address: std::net::SocketAddr = leader_harness
        .base_url
        .trim_start_matches("http://")
        .parse()
        .unwrap();
    let follower_harness = Harness::start(HarnessOptions {
        council: Some(Arc::clone(&follower)),
        node_name: Some(format!("node-{}", 3 - leader_id)),
        membership: Some(vec![NodeMembershipInfo {
            node_id: reliaburger::meat::NodeId::new(&leader_name),
            address: leader_address,
            api_advertised: true,
            jobs: None,
            ingress: None,
        }]),
        ..Default::default()
    })
    .await;

    // What the follower's build runner asks for after its push.
    let response = post_build_sign(
        &follower_harness.base_url,
        Some(TEST_SERVICE_TOKEN),
        serde_json::json!({
            "build_id": build_id,
            "namespace": "default",
            "digests": [digest.as_str()],
        }),
    )
    .await;
    let status = response.status().as_u16();
    assert_eq!(status, 204, "{:?}", response.text().await);
    assert!(carries_a_verified_signature(&leader, &digest).await);
}
