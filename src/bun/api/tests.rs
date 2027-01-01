#[tokio::test]
async fn registry_query_response_refuses_an_oversized_catalogue() {
    use crate::pickle::authority::{MAX_REGISTRY_PROPOSAL_BYTES, RegistryQueryResponse};
    let mut catalog = crate::pickle::types::ManifestCatalog::default();
    catalog
        .repository_owners
        .insert("repository".into(), "x".repeat(MAX_REGISTRY_PROPOSAL_BYTES));
    assert_eq!(
        super::registry::bounded_registry_query_response(RegistryQueryResponse::Repository(
            Box::new(catalog)
        ))
        .await
        .status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        super::registry::bounded_registry_query_response(RegistryQueryResponse::Repository(
            Default::default()
        ))
        .await
        .status(),
        axum::http::StatusCode::OK
    );
}

use super::faults::{NODE_FAULT_CLEAR_BUDGET, NODE_REQUEST_TIMEOUT};
use super::node_info::{
    DESIRED_APPS_FORWARDED_HEADER, council_app_evidence, filter_desired_apps_for_scope,
    valid_path_label,
};
use super::ui::statuses_to_dashboard_apps;
use super::upgrade::{UPGRADE_FORWARDED_HEADER, check_council_can_roll};
use super::*;
use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use crate::bun::agent::BunAgent;
use crate::grill::mock::MockGrill;
use crate::grill::port::PortAllocator;
use tokio_util::sync::CancellationToken;

#[test]
fn desired_app_diagnostics_filter_to_the_token_scope() {
    let auth = crate::sesame::auth::AuthContext {
        token_name: "tenant-a".to_string(),
        principal_id: "token:test".to_string(),
        role: crate::sesame::types::ApiRole::ReadOnly,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: crate::sesame::types::ApiRole::ReadOnly,
        scoped_apps: Some(vec!["api".to_string()]),
        scoped_namespaces: Some(vec!["tenant-a".to_string()]),
    };
    let evidence = |app: &str, namespace: &str| crate::bun::diagnostics::DesiredAppEvidence {
        drain_waiting: Vec::new(),
        force_stopped_on: Vec::new(),
        moving_copies: Vec::new(),
        owner: None,
        app: app.to_string(),
        namespace: namespace.to_string(),
        desired_replicas: 1,
        scheduled_replicas: 1,
        placements: Default::default(),
        service_port: Some(8080),
        volume_held_on: Vec::new(),
        blocked: None,
        volume_home_away: None,
        volume_home_unheard: None,
        unschedulable: None,
        rollout_failed: None,
        rollout_waiting_on: Vec::new(),
        volume_homes: Vec::new(),
        managed_volumes: Vec::new(),
        stopped: false,
        cpu_autoscale: None,
        standby: None,
        last_rehearsal: None,
    };

    let visible = filter_desired_apps_for_scope(
        vec![
            evidence("api", "tenant-a"),
            evidence("worker", "tenant-a"),
            evidence("api", "tenant-b"),
        ],
        Some(&auth),
    );

    assert_eq!(visible, vec![evidence("api", "tenant-a")]);
}

#[test]
fn internal_path_names_are_single_dns_labels() {
    for valid in ["api", "api-v2", "a1"] {
        assert!(valid_path_label(valid), "rejected {valid:?}");
    }
    for invalid in ["", "API", "-api", "api-", "api.default", "api;id"] {
        assert!(!valid_path_label(invalid), "accepted {invalid:?}");
    }
}

/// Start a test agent and return the router and shutdown handle.
fn test_setup() -> (Router, CancellationToken) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());

    tokio::spawn(async move {
        agent.run().await;
    });

    let app = router(
        cmd_tx, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    );
    (app, shutdown)
}

/// `GET /v1/apps` → `BunClient::current_resources` → `generate_plan`:
/// the full dry-run diff chain against a live standalone agent. Before
/// the endpoint existed, every dry-run caller passed `current = None`,
/// so the tested Update/Unchanged diff in plan.rs was dead in production.
#[tokio::test]
async fn current_apps_feeds_the_dry_run_diff() {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let app = router(
        cmd_tx.clone(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );

    // Deploy one app through the agent, as apply would.
    let config = crate::config::Config::parse("[app.web]\nimage = \"myapp:v1\"\n").unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while ev_rx.recv().await.is_some() {}

    // Serve the router for a real client round-trip.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let serving = shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .unwrap();
    });

    let client = crate::relish::client::BunClient::new(&format!("http://{address}"));
    let current = client.current_resources().await.unwrap();
    assert!(
        current
            .iter()
            .any(|r| r.resource == "app.web" && r.image.as_deref() == Some("myapp:v1")),
        "deployed app missing from /v1/apps: {current:?}"
    );

    // Same image diffs Unchanged; a bumped image diffs Update; the
    // running app absent from a config is reported, never "destroyed".
    let same = crate::config::Config::parse("[app.web]\nimage = \"myapp:v1\"\n").unwrap();
    let plan = crate::relish::plan::generate_plan(&same, Some(&current));
    assert_eq!((plan.to_update, plan.unchanged), (0, 1), "{plan:?}");

    let changed = crate::config::Config::parse(
        "[app.web]\nimage = \"myapp:v1\"\nreplicas = 3\nport = 8081\n",
    )
    .unwrap();
    let plan = crate::relish::plan::generate_plan(&changed, Some(&current));
    assert_eq!(plan.to_update, 1, "same-image change was missed: {plan:?}");

    let bumped = crate::config::Config::parse("[app.web]\nimage = \"myapp:v2\"\n").unwrap();
    let plan = crate::relish::plan::generate_plan(&bumped, Some(&current));
    assert_eq!((plan.to_create, plan.to_update), (0, 1), "{plan:?}");

    let unrelated = crate::config::Config::parse("[app.other]\nimage = \"o:v1\"\n").unwrap();
    let plan = crate::relish::plan::generate_plan(&unrelated, Some(&current));
    assert_eq!(plan.not_in_config, 1, "{plan:?}");

    shutdown.cancel();
    let _ = server.await;
}

/// Build a router whose local `MayoStore` already holds `samples`
/// (`(metric_name, app_filter, value)` where `app_filter` is the
/// `namespace/app` label written under the `app` key). Used to drive the
/// per-app metrics endpoint through the real HTTP route.
async fn test_setup_with_metrics(
    samples: &[(&str, &str, f64)],
) -> (Router, CancellationToken, tempfile::TempDir) {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let timed: Vec<(&str, &str, &str, u64, f64)> = samples
        .iter()
        .map(|(name, app, value)| (*name, *app, "instance-0", now, *value))
        .collect();
    test_setup_with_timed_metrics(&timed).await
}

/// One stored sample: `(name, app label, instance, extra labels, time, value)`.
pub(super) type LabelledSample<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a [(&'a str, &'a str)],
    u64,
    f64,
);

/// Like [`test_setup_with_metrics`], with an explicit instance label
/// and timestamp per sample: `(name, app label, instance, time, value)`.
async fn test_setup_with_timed_metrics(
    samples: &[(&str, &str, &str, u64, f64)],
) -> (Router, CancellationToken, tempfile::TempDir) {
    let labelled: Vec<LabelledSample<'_>> = samples
        .iter()
        .map(|(name, app, instance, at, value)| (*name, *app, *instance, &[][..], *at, *value))
        .collect();
    test_setup_with_labelled_metrics(&labelled).await
}

/// [`test_setup_with_timed_metrics`], with extra labels per sample (a
/// histogram bucket's `le`, say).
pub(super) async fn test_setup_with_labelled_metrics(
    samples: &[LabelledSample<'_>],
) -> (Router, CancellationToken, tempfile::TempDir) {
    use crate::mayo::types::{MetricKey, Sample};

    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });

    let dir = tempfile::tempdir().unwrap();
    let mut store = MayoStore::new(dir.path().to_path_buf());
    for (name, app_filter, instance, extra, timestamp, value) in samples {
        let mut labels = std::collections::BTreeMap::new();
        labels.insert("app".to_string(), app_filter.to_string());
        labels.insert("instance".to_string(), instance.to_string());
        for (label, label_value) in *extra {
            labels.insert(label.to_string(), label_value.to_string());
        }
        let key = MetricKey::with_labels(*name, labels);
        store.insert(&key, Sample::at(*timestamp, *value));
    }
    store.flush().await.unwrap();
    let mayo = Some(Arc::new(RwLock::new(store)));

    let app = router(
        cmd_tx, mayo, None, None, None, None, None, None, None, None, None, None, 9117, None,
    );
    (app, shutdown, dir)
}

/// Build a single-node council, initialised as leader and seeded with a
/// real `SecurityState` (four CAs, an age keypair, an OIDC config). `tag`
/// labels a private temp dir; repeated tags cannot collide across processes.
pub(super) async fn seeded_council(tag: &str) -> Arc<crate::council::CouncilNode> {
    seeded_council_with_log(tag).await.0
}

/// [`seeded_council`], with a handle on its Raft log so a test can read
/// what was written.
async fn seeded_council_with_log(
    tag: &str,
) -> (
    Arc<crate::council::CouncilNode>,
    crate::council::log_store::MemLogStore,
) {
    let (node, log, _) = seeded_council_with_init(tag).await;
    (node, log)
}

/// [`seeded_council_with_log`], with the cluster's init result too: its
/// `node_certificate` is a valid TLS identity for `node-1`.
pub(super) async fn seeded_council_with_init(
    tag: &str,
) -> (
    Arc<crate::council::CouncilNode>,
    crate::council::log_store::MemLogStore,
    crate::sesame::init::InitResult,
) {
    use std::collections::BTreeMap;

    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};

    let log = MemLogStore::new();
    let raft_router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, raft_router.clone());
    let node = crate::council::CouncilNode::new(
        1,
        CouncilConfig::default(),
        network,
        log.clone(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    raft_router.register(1, &node).await;
    let mut members = BTreeMap::new();
    members.insert(
        1,
        CouncilNodeInfo {
            addr: "127.0.0.1:9444".parse().unwrap(),
            name: "node-1".into(),
        },
    );
    node.initialize(members).await.unwrap();

    let dir = tempfile::Builder::new()
        .prefix(&format!("rb-api-seeded-{tag}-"))
        .tempdir()
        .unwrap();
    let init = crate::sesame::init::initialize_cluster("apitest", "node-1").unwrap();
    drop(dir);

    // Retry while leadership settles after initialize: milliseconds, but
    // the bound only catches a council that never elects (#2955).
    let deadline = tokio::time::Instant::now() + crate::council::ELECTION_HANG_GUARD;
    loop {
        let req = RaftRequest::SecurityStateInit(Box::new(init.security_state.clone()));
        if node.write(req).await.is_ok() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("seeding SecurityState timed out");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    (Arc::new(node), log, init)
}

/// Send a GET to `uri` against `app` and return (status, body bytes).
async fn get(app: Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

/// GET `uri` with an optional Authorization header; return the status.
async fn get_status(app: Router, uri: &str, bearer: Option<&str>) -> StatusCode {
    let mut req = axum::http::Request::builder().uri(uri);
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    app.oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

/// Build a router (with a running MockGrill agent) whose token store holds
/// `tokens` and whose auth layer knows `service_token`.
async fn setup_with_auth(
    tokens: Vec<crate::sesame::types::ApiToken>,
    service_token: Option<String>,
) -> (Router, CancellationToken) {
    setup_with_auth_and_readiness(
        tokens,
        service_token,
        crate::bun::readiness::ReadinessTracker::new(),
    )
    .await
}

async fn setup_with_auth_and_readiness(
    tokens: Vec<crate::sesame::types::ApiToken>,
    service_token: Option<String>,
    readiness: crate::bun::readiness::ReadinessTracker,
) -> (Router, CancellationToken) {
    setup_with_auth_readiness_and_leases(
        tokens,
        service_token,
        readiness,
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
    )
    .await
}

async fn setup_with_auth_readiness_and_leases(
    tokens: Vec<crate::sesame::types::ApiToken>,
    service_token: Option<String>,
    readiness: crate::bun::readiness::ReadinessTracker,
    static_capabilities: crate::bun::capabilities::StaticCapabilities,
    local_test_leases: Option<crate::testkit::lease::LocalLeaseStore>,
) -> (Router, CancellationToken) {
    setup_with_auth_readiness_leases_and_events(
        tokens,
        service_token,
        readiness,
        static_capabilities,
        local_test_leases,
        None,
    )
    .await
}

pub(super) async fn setup_with_auth_readiness_leases_and_events(
    tokens: Vec<crate::sesame::types::ApiToken>,
    service_token: Option<String>,
    readiness: crate::bun::readiness::ReadinessTracker,
    static_capabilities: crate::bun::capabilities::StaticCapabilities,
    local_test_leases: Option<crate::testkit::lease::LocalLeaseStore>,
    events: Option<Arc<RwLock<crate::bun::events::EventStore>>>,
) -> (Router, CancellationToken) {
    setup_with_auth_leases_events_and_council(
        tokens,
        service_token,
        readiness,
        static_capabilities,
        local_test_leases,
        events,
        None,
    )
    .await
}

pub(super) async fn setup_with_auth_leases_events_and_council(
    tokens: Vec<crate::sesame::types::ApiToken>,
    service_token: Option<String>,
    readiness: crate::bun::readiness::ReadinessTracker,
    static_capabilities: crate::bun::capabilities::StaticCapabilities,
    local_test_leases: Option<crate::testkit::lease::LocalLeaseStore>,
    events: Option<Arc<RwLock<crate::bun::events::EventStore>>>,
    council: Option<Arc<crate::council::CouncilNode>>,
) -> (Router, CancellationToken) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        council,
        Some(store),
        service_token,
        None,
        None,
        None,
        None,
        9117,
        events,
        None,
        None,
        "default".to_string(),
        None,
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        static_capabilities,
        readiness,
        local_test_leases,
        None,
        None,
        None,
    );
    (app, shutdown)
}

/// [`setup_with_auth_leases_events_and_council`] with a deploy history,
/// which `relish rollback` needs before it reads the council's targets.
pub(super) async fn setup_with_council_and_deploy_history(
    tokens: Vec<crate::sesame::types::ApiToken>,
    council: Arc<crate::council::CouncilNode>,
) -> (Router, CancellationToken) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let mut agent = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    tokio::spawn(async move {
        agent.run().await;
    });
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        Some(Arc::new(RwLock::new(
            crate::bun::agent::DeployHistory::default(),
        ))),
        None,
        None,
        Some(council),
        Some(store),
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
        None,
        None,
        "default".to_string(),
        None,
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
    (app, shutdown)
}

fn a_user_token(role: crate::sesame::types::ApiRole) -> (crate::sesame::types::ApiToken, String) {
    named_user_token("u", role)
}

pub(super) fn named_user_token(
    name: &str,
    role: crate::sesame::types::ApiRole,
) -> (crate::sesame::types::ApiToken, String) {
    let created = crate::sesame::token::create_token(
        name,
        role,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    (created.token, created.plaintext)
}

#[tokio::test]
async fn router_stays_open_when_no_user_tokens_exist() {
    let (app, shutdown) = setup_with_auth(vec![], None).await;
    assert_eq!(get_status(app, "/v1/status", None).await, StatusCode::OK);
    shutdown.cancel();
}

/// The bootstrap window opens only when the store is *empty*. A store whose
/// every token has expired is not empty, so it still refuses a caller with
/// no token: expiry must never quietly reopen the API (F05 I2).
#[tokio::test]
async fn a_store_whose_every_token_has_expired_still_refuses_an_anonymous_request() {
    let expired_at = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
    let tokens = [
        ("admin", crate::sesame::types::ApiRole::Admin),
        ("ci", crate::sesame::types::ApiRole::Deployer),
    ]
    .into_iter()
    .map(|(name, role)| {
        crate::sesame::token::create_token(
            name,
            role,
            crate::sesame::types::TokenScope::default(),
            Some(expired_at),
        )
        .unwrap()
        .token
    })
    .collect();
    let (app, shutdown) = setup_with_auth(tokens, None).await;
    assert_eq!(
        get_status(app, "/v1/status", None).await,
        StatusCode::UNAUTHORIZED
    );
    shutdown.cancel();
}

#[tokio::test]
async fn an_expired_token_gets_401() {
    let (live, _) = named_user_token("admin", crate::sesame::types::ApiRole::Admin);
    let expired = crate::sesame::token::create_token(
        "old-ci",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope::default(),
        Some(std::time::SystemTime::now() - std::time::Duration::from_secs(60)),
    )
    .unwrap();
    let (app, shutdown) = setup_with_auth(vec![live, expired.token], None).await;
    assert_eq!(
        get_status(app, "/v1/status", Some(&expired.plaintext)).await,
        StatusCode::UNAUTHORIZED
    );
    shutdown.cancel();
}

#[tokio::test]
async fn protected_route_returns_401_without_a_token_once_a_user_token_exists() {
    let (token, _pt) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    assert_eq!(
        get_status(app, "/v1/status", None).await,
        StatusCode::UNAUTHORIZED
    );
    shutdown.cancel();
}

#[tokio::test]
async fn external_path_refuses_the_open_bootstrap_window() {
    let (app, shutdown) = test_setup();
    let body = serde_json::json!({
        "source": "api",
        "source_namespace": "default",
        "destination": "example.com",
        "destination_namespace": "default",
        "port": 443
    });
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/path")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn external_path_needs_admin_policy_and_exact_destination() {
    use crate::testkit::safety::{ClusterSafetyClass, OperationPermission};

    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let mut capabilities = crate::bun::capabilities::StaticCapabilities::default();
    capabilities.test_policy.safety_class = ClusterSafetyClass::Staging;
    capabilities
        .test_policy
        .allowed_operations
        .insert(OperationPermission::ProbeExternalDestination);
    capabilities.test_policy.external_probe_allowlist = vec!["example.com:443".to_string()];
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        capabilities,
        None,
    )
    .await;

    let body = |port| {
        serde_json::json!({
            "source": "api",
            "source_namespace": "default",
            "destination": "example.com",
            "destination_namespace": "default",
            "port": port
        })
        .to_string()
    };
    assert_eq!(
        post_status(app.clone(), "/v1/path", &plaintext, &body(80)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_status(app.clone(), "/v1/path", &plaintext, &body(0)).await,
        StatusCode::BAD_REQUEST
    );
    // The exact allowlisted destination passes the policy boundary and
    // reaches the local-source check. No workload was seeded, hence 404.
    assert_eq!(
        post_status(app, "/v1/path", &plaintext, &body(443)).await,
        StatusCode::NOT_FOUND
    );
    shutdown.cancel();
}

#[tokio::test]
async fn websocket_upgrade_requires_a_token() {
    let (token, _plaintext) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    assert_eq!(
        get_status(app, "/v1/ws/events", None).await,
        StatusCode::UNAUTHORIZED
    );
    shutdown.cancel();
}

#[tokio::test]
async fn protected_route_returns_200_with_a_valid_token() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    assert_eq!(
        get_status(app, "/v1/status", Some(&plaintext)).await,
        StatusCode::OK
    );
    shutdown.cancel();
}

pub(super) fn lease_static_capabilities() -> crate::bun::capabilities::StaticCapabilities {
    crate::bun::capabilities::StaticCapabilities {
        test_policy: crate::testkit::safety::ClusterTestPolicy {
            safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                crate::testkit::safety::OperationPermission::ProvisionIsolatedWorkloads,
            ]),
            max_lease_seconds: 60,
            ..crate::testkit::safety::ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    }
}

fn capacity_static_capabilities() -> crate::bun::capabilities::StaticCapabilities {
    crate::bun::capabilities::StaticCapabilities {
        test_policy: crate::testkit::safety::ClusterTestPolicy {
            safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                crate::testkit::safety::OperationPermission::ProvisionIsolatedWorkloads,
                crate::testkit::safety::OperationPermission::SaturateCapacity,
            ]),
            max_lease_seconds: 60,
            ..crate::testkit::safety::ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    }
}

fn node_fault_static_capabilities() -> crate::bun::capabilities::StaticCapabilities {
    crate::bun::capabilities::StaticCapabilities {
        test_policy: crate::testkit::safety::ClusterTestPolicy {
            safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                crate::testkit::safety::OperationPermission::AlterNodeState,
            ]),
            ..crate::testkit::safety::ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    }
}

fn node_pressure_static_capabilities() -> crate::bun::capabilities::StaticCapabilities {
    crate::bun::capabilities::StaticCapabilities {
        test_policy: crate::testkit::safety::ClusterTestPolicy {
            safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                crate::testkit::safety::OperationPermission::SaturateCapacity,
            ]),
            max_node_pressure_cpu_percent: 80,
            max_node_pressure_memory_percent: 90,
            ..crate::testkit::safety::ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    }
}

pub(super) fn workload_fault_static_capabilities() -> crate::bun::capabilities::StaticCapabilities {
    crate::bun::capabilities::StaticCapabilities {
        test_policy: crate::testkit::safety::ClusterTestPolicy {
            safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                crate::testkit::safety::OperationPermission::InjectWorkloadFaults,
            ]),
            ..crate::testkit::safety::ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    }
}

fn workload_fault_body(acknowledged: bool, injected_by: &str) -> String {
    serde_json::to_string(&crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::DnsNxdomain,
        target_service: "web".to_string(),
        namespace: None,
        target_instance: None,
        target_node: None,
        duration: std::time::Duration::from_secs(30),
        injected_by: injected_by.to_string(),
        reason: Some("fault authorisation test".to_string()),
        include_leader: false,
        override_safety: false,
        acknowledged,
    })
    .unwrap()
}

fn council_partition_body(acknowledged: bool) -> String {
    serde_json::to_string(&crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::CouncilPartition {
            peers: vec!["node-b".to_string()],
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some("node-a".to_string()),
        duration: std::time::Duration::from_secs(30),
        injected_by: "untrusted-client-value".to_string(),
        reason: Some("api policy test".to_string()),
        include_leader: true,
        override_safety: false,
        acknowledged,
    })
    .unwrap()
}

fn node_kill_body(acknowledged: bool) -> String {
    serde_json::to_string(&crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::NodeKill {
            kill_containers: false,
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some("node-a".to_string()),
        duration: std::time::Duration::from_secs(30),
        injected_by: "untrusted-client-value".to_string(),
        reason: Some("api policy test".to_string()),
        include_leader: false,
        override_safety: false,
        acknowledged,
    })
    .unwrap()
}

fn node_pressure_body(acknowledged: bool) -> String {
    serde_json::to_string(&crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::NodePressure {
            cpu_percentage: 80,
            memory_percentage: 90,
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some("node-a".to_string()),
        duration: std::time::Duration::from_secs(30),
        injected_by: "untrusted-client-value".to_string(),
        reason: Some("api pressure policy test".to_string()),
        include_leader: false,
        override_safety: false,
        acknowledged,
    })
    .unwrap()
}

#[tokio::test]
async fn deployer_cannot_alter_node_state_even_with_grant_and_acknowledgement() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    let status = post_status(app, "/v1/fault", &plaintext, &node_kill_body(true)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn deployer_cannot_partition_a_council_member() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    let status = post_status(app, "/v1/fault", &plaintext, &council_partition_body(true)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn council_partition_requires_explicit_acknowledgement() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    let (status, body) = post_authenticated(
        app,
        "/v1/fault",
        &plaintext,
        &council_partition_body(false),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("acknowledgement"));
    shutdown.cancel();
}

#[tokio::test]
async fn admin_cannot_alter_node_state_without_the_server_grant() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;

    let status = post_status(app, "/v1/fault", &plaintext, &node_kill_body(true)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn admin_node_fault_requires_explicit_acknowledgement() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    let (status, body) =
        post_authenticated(app, "/v1/fault", &plaintext, &node_kill_body(false), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("acknowledgement"));
    shutdown.cancel();
}

#[tokio::test]
async fn admin_with_node_grant_and_acknowledgement_needs_cluster_evidence() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    let (status, body) =
        post_authenticated(app, "/v1/fault", &plaintext, &node_kill_body(true), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8_lossy(&body).contains("council evidence"));
    shutdown.cancel();
}

/// A token scoped to some apps or namespaces carries `scope`.
fn a_scoped_token(
    role: crate::sesame::types::ApiRole,
    scope: crate::sesame::types::TokenScope,
) -> (crate::sesame::types::ApiToken, String) {
    let created = crate::sesame::token::create_token("scoped", role, scope, None).unwrap();
    (created.token, created.plaintext)
}

/// A node fault acts on every tenant the node runs, so an Admin token
/// scoped to some namespaces or apps is refused it, whatever the server's
/// grant and the acknowledgement say. The refusal names the scope.
#[tokio::test]
async fn scoped_admin_is_refused_every_node_fault() {
    let scopes = [
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        crate::sesame::types::TokenScope {
            apps: Some(vec!["web".to_string()]),
            namespaces: None,
        },
    ];
    for scope in scopes {
        for (capabilities, body) in [
            (node_fault_static_capabilities(), node_kill_body(true)),
            (
                node_fault_static_capabilities(),
                council_partition_body(true),
            ),
            (
                node_pressure_static_capabilities(),
                node_pressure_body(true),
            ),
        ] {
            let (token, plaintext) =
                a_scoped_token(crate::sesame::types::ApiRole::Admin, scope.clone());
            let (app, shutdown) = setup_with_auth_readiness_and_leases(
                vec![token],
                None,
                crate::bun::readiness::ReadinessTracker::new(),
                capabilities,
                None,
            )
            .await;

            let (status, answer) =
                post_authenticated(app, "/v1/fault", &plaintext, &body, None).await;
            let answer = String::from_utf8_lossy(&answer);
            assert_eq!(status, StatusCode::FORBIDDEN, "{scope:?} {body}: {answer}");
            assert!(
                answer.contains("scoped tokens"),
                "{scope:?} {body}: {answer}"
            );
            shutdown.cancel();
        }
    }
}

/// The scope check changes nothing for an unscoped Admin: each node fault
/// still passes authorisation and stops where it did before, at this unit
/// router's missing council evidence.
#[tokio::test]
async fn unscoped_admin_still_passes_node_fault_authorisation() {
    for (capabilities, body) in [
        (node_fault_static_capabilities(), node_kill_body(true)),
        (
            node_pressure_static_capabilities(),
            node_pressure_body(true),
        ),
    ] {
        let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
        let (app, shutdown) = setup_with_auth_readiness_and_leases(
            vec![token],
            None,
            crate::bun::readiness::ReadinessTracker::new(),
            capabilities,
            None,
        )
        .await;

        let (status, answer) = post_authenticated(app, "/v1/fault", &plaintext, &body, None).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            String::from_utf8_lossy(&answer)
        );
        shutdown.cancel();
    }
}

#[tokio::test]
async fn node_pressure_uses_capacity_permission_and_explicit_acknowledgement() {
    let (deployer, deployer_plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (admin, admin_plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![deployer, admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_pressure_static_capabilities(),
        None,
    )
    .await;

    assert_eq!(
        post_status(
            app.clone(),
            "/v1/fault",
            &deployer_plaintext,
            &node_pressure_body(true)
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/fault",
        &admin_plaintext,
        &node_pressure_body(false),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("acknowledgement"));

    // Authorisation now succeeds; this unit router then fails closed
    // because it has no live council evidence for the target node.
    assert_eq!(
        post_status(
            app,
            "/v1/fault",
            &admin_plaintext,
            &node_pressure_body(true)
        )
        .await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    shutdown.cancel();
}

#[tokio::test]
async fn deployer_cannot_route_a_clear_without_any_reversal_grant() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    assert_eq!(
        delete_authenticated(app, "/v1/fault/1?node=node-a&acknowledged=true", &plaintext,).await,
        StatusCode::FORBIDDEN
    );
    shutdown.cancel();
}

#[tokio::test]
async fn node_routing_does_not_require_destructive_acknowledgement() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    assert_eq!(
        delete_authenticated(app, "/v1/fault/1?node=node-a", &plaintext).await,
        StatusCode::OK
    );
    shutdown.cancel();
}

#[tokio::test]
async fn authorised_node_fault_reversal_reaches_the_owning_agent() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        node_fault_static_capabilities(),
        None,
    )
    .await;

    assert_eq!(
        delete_authenticated(app, "/v1/fault/1?node=node-a&acknowledged=true", &plaintext,).await,
        StatusCode::OK
    );
    shutdown.cancel();
}

#[tokio::test]
async fn fault_principal_comes_from_authentication_not_the_request_body() {
    let (token, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
    )
    .await;
    let body = workload_fault_body(true, "mallory");
    assert_eq!(
        post_status(app.clone(), "/v1/fault", &plaintext, &body).await,
        StatusCode::OK
    );

    let (status, body) = get_authenticated(app, "/v1/fault", &plaintext).await;
    assert_eq!(status, StatusCode::OK);
    let faults: Vec<crate::smoker::types::FaultSummary> = serde_json::from_slice(&body).unwrap();
    assert_eq!(faults[0].injected_by, "alice");
    shutdown.cancel();
}

#[tokio::test]
async fn deployer_cannot_inject_a_workload_fault_without_the_server_grant() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    let status = post_status(
        app,
        "/v1/fault",
        &plaintext,
        &workload_fault_body(true, "untrusted"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn workload_fault_grant_still_requires_explicit_acknowledgement() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
    )
    .await;
    let status = post_status(
        app,
        "/v1/fault",
        &plaintext,
        &workload_fault_body(false, "untrusted"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn workload_fault_grant_allows_an_acknowledging_deployer() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
    )
    .await;
    let status = post_status(
        app,
        "/v1/fault",
        &plaintext,
        &workload_fault_body(true, "untrusted"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    shutdown.cancel();
}

#[tokio::test]
async fn workload_fault_clear_needs_the_grant_but_not_injection_acknowledgement() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    assert_eq!(
        delete_authenticated(app, "/v1/fault/999", &plaintext).await,
        StatusCode::FORBIDDEN
    );
    shutdown.cancel();

    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
    )
    .await;
    assert_eq!(
        delete_authenticated(app, "/v1/fault/999", &plaintext).await,
        StatusCode::OK
    );
    shutdown.cancel();
}

/// A node forwarding a clear gives the owning node [`NODE_REQUEST_TIMEOUT`].
/// When the owning agent is busy, the owning node must still answer inside
/// that, with its own retryable 504, instead of letting the forwarder's
/// deadline pass first.
///
/// The busy agent answers neither the injection lookup nor the clear, so
/// both must spend the one [`NODE_FAULT_CLEAR_BUDGET`]. Time is paused, so
/// the elapsed time is exact on any host: a lookup outside the budget
/// failed here as "the clear never answered" (#2902).
#[tokio::test(start_paused = true)]
async fn a_clear_answers_within_its_budget_when_the_agent_is_busy() {
    // An agent that never gets round to the command.
    let (cmd_tx, _cmd_rx) = mpsc::channel(4);
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
        None,
        None,
        "default".to_string(),
        Some("node-2".to_string()),
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        workload_fault_static_capabilities(),
        crate::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        None,
    );
    let started = tokio::time::Instant::now();
    let response = tokio::time::timeout(
        NODE_REQUEST_TIMEOUT * 2,
        app.oneshot(
            axum::http::Request::builder()
                .method("DELETE")
                .uri("/v1/fault/7")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("the clear never answered")
    .unwrap();
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        started.elapsed() <= NODE_FAULT_CLEAR_BUDGET,
        "the clear took {:?}, over its {NODE_FAULT_CLEAR_BUDGET:?} budget",
        started.elapsed()
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&body).contains("retry the clear"),
        "{}",
        String::from_utf8_lossy(&body)
    );
}

/// A fault's start time and reason come from its own record, so they're
/// still listed once its `fault.injected` event has left the events ring
/// (#2843).
#[tokio::test]
async fn a_fault_keeps_its_start_and_reason_after_the_events_ring_wraps() {
    let (token, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Deployer);
    let events = Arc::new(RwLock::new(crate::bun::events::EventStore::new()));
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
        Some(Arc::clone(&events)),
    )
    .await;
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(
        post_status(
            app.clone(),
            "/v1/fault",
            &plaintext,
            &workload_fault_body(true, "alice")
        )
        .await,
        StatusCode::OK
    );

    {
        let mut ring = events.write().await;
        for index in 0..crate::bun::events::EVENT_BUFFER_CAP + 1 {
            ring.record(
                before,
                crate::bun::events::EventKind::Restart,
                crate::bun::events::EventSeverity::Info,
                None,
                None,
                None,
                format!("busy node event {index}"),
            );
        }
    }
    let ring = events
        .read()
        .await
        .recent(crate::bun::events::EVENT_BUFFER_CAP, None, None);
    assert!(
        ring.iter()
            .all(|event| event.action.as_deref() != Some("fault.injected")),
        "the ring has wrapped past the injection"
    );

    let (status, body) = get_authenticated(app, "/v1/fault", &plaintext).await;
    assert_eq!(status, StatusCode::OK);
    let faults: Vec<crate::smoker::types::FaultSummary> = serde_json::from_slice(&body).unwrap();
    assert_eq!(faults.len(), 1);
    let started = faults[0].started_at_unix_secs.expect("a start time");
    assert!(started >= before, "{started} < {before}");
    assert_eq!(faults[0].duration_secs, Some(30));
    assert_eq!(
        faults[0].reason.as_deref(),
        Some("fault authorisation test")
    );
    assert_eq!(faults[0].namespace.as_deref(), Some("default"));
    shutdown.cancel();
}

#[tokio::test]
async fn a_fault_reason_over_the_cap_is_refused() {
    let (token, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
    )
    .await;
    let mut request: crate::smoker::types::FaultRequest =
        serde_json::from_str(&workload_fault_body(true, "alice")).unwrap();
    request.reason = Some("x".repeat(crate::smoker::types::MAX_FAULT_REASON_CHARS + 1));
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/fault",
        &plaintext,
        &serde_json::to_string(&request).unwrap(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        String::from_utf8_lossy(&body).contains("at most 256 characters"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (_, body) = get_authenticated(app, "/v1/fault", &plaintext).await;
    let faults: Vec<crate::smoker::types::FaultSummary> = serde_json::from_slice(&body).unwrap();
    assert!(faults.is_empty(), "nothing was injected");
    shutdown.cancel();
}

#[tokio::test]
async fn injected_and_cleared_faults_emit_authenticated_structured_audit_events() {
    let (token, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Deployer);
    let events = Arc::new(RwLock::new(crate::bun::events::EventStore::new()));
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
        Some(Arc::clone(&events)),
    )
    .await;
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/fault",
        &plaintext,
        &workload_fault_body(true, "mallory"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let summary: crate::smoker::types::FaultSummary = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        delete_authenticated(app, &format!("/v1/fault/{}", summary.id), &plaintext).await,
        StatusCode::OK
    );

    let recorded = events.read().await.recent(10, None, None);
    assert_eq!(recorded.len(), 2);
    let injected = &recorded[0];
    assert_eq!(injected.action.as_deref(), Some("fault.injected"));
    assert!(
        injected
            .principal
            .as_deref()
            .is_some_and(|principal| principal.starts_with("token:")),
        "audit principal must identify the authenticated credential"
    );
    assert_eq!(
        injected.details.get("fault_type").map(String::as_str),
        Some("DnsNxdomain")
    );
    assert_eq!(
        injected.details.get("duration_seconds").map(String::as_str),
        Some("30")
    );
    assert!(!injected.message.contains("mallory"));
    let cleared = &recorded[1];
    assert_eq!(cleared.action.as_deref(), Some("fault.cleared"));
    assert_eq!(cleared.principal, injected.principal);
    assert_eq!(
        cleared.details.get("fault_id"),
        Some(&summary.id.to_string())
    );
    shutdown.cancel();
}

#[tokio::test]
async fn lease_policy_denies_provisioning_by_default() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    let (status, _) = post_authenticated(
        app,
        "/v1/test/leases",
        &plaintext,
        r#"{"ttl_seconds":30}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// A router whose task arrays are volatile and in memory, so standalone job
/// admission works without durable storage.
async fn setup_with_leases_council_and_arrays(
    tokens: Vec<crate::sesame::types::ApiToken>,
    local_test_leases: Option<crate::testkit::lease::LocalLeaseStore>,
    council: Option<Arc<crate::council::CouncilNode>>,
) -> (
    Router,
    Arc<crate::bun::task_array_leader::TaskArrayService>,
    CancellationToken,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let mut agent = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    tokio::spawn(async move {
        agent.run().await;
    });
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    // A fake executor that succeeds every task, so runs finish.
    // Lasts until the process exits: the leader loop outlives the test's
    // body, and would write the tasks again after a `TempDir` went (#3039).
    let directory = crate::process_scratch::process_scratch_dir();
    let node = crate::bun::task_array_node::TaskArrayNode::new(
        crate::bun::task_array_node::TaskArrayNodeConfig {
            root: directory.join("tasks"),
            policy: Default::default(),
            default_concurrency: 8,
            backoff: (std::time::Duration::ZERO, std::time::Duration::ZERO),
            group_commit: Default::default(),
            audit_dir: None,
        },
        crate::bun::task_array_node::NodeRunner::Fake(
            crate::bun::task_executor::FakeRunner::always_succeeds(),
        ),
    );
    let arrays = Arc::new(
        crate::bun::task_array_leader::TaskArrayService::with_timings(
            Some(Arc::new(node)),
            std::time::Duration::from_millis(10),
            std::time::Duration::from_secs(30),
        ),
    );
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        council,
        Some(store),
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
        None,
        None,
        "default".to_string(),
        None,
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        lease_static_capabilities(),
        crate::bun::readiness::ReadinessTracker::new(),
        local_test_leases,
        None,
        None,
        Some(Arc::clone(&arrays)),
    );
    (app, arrays, shutdown)
}

/// A job lease's apply takes the common job lifecycle. With a council the
/// lease lives in Raft like any other, its jobs join it before their
/// deployment is admitted, and nothing runs on the receiving node's agent.
#[tokio::test]
async fn leased_apply_with_jobs_uses_the_common_job_lifecycle() {
    let council = seeded_council("leased-common-jobs").await;
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (other, other_text) = named_user_token("other", crate::sesame::types::ApiRole::Deployer);
    let (mut scoped, scoped_text) =
        named_user_token("scoped", crate::sesame::types::ApiRole::Deployer);
    scoped.scope.apps = Some(vec!["batch".into()]);
    let (app, _arrays, shutdown) = setup_with_leases_council_and_arrays(
        vec![token, other, scoped],
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let body = r#"{"ttl_seconds":60,"scope":"node_jobs"}"#;
    assert_eq!(
        post_authenticated(app.clone(), "/v1/test/leases", &scoped_text, body, None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, bytes) =
        post_authenticated(app.clone(), "/v1/test/leases", &plaintext, body, None).await;
    assert_eq!(status, StatusCode::CREATED);
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&bytes).unwrap();
    assert!(
        council
            .desired_state()
            .await
            .test_leases
            .contains_key(&lease.lease_id),
        "a job lease lives in Raft with a council"
    );
    assert_eq!(
        post_authenticated(
            app.clone(),
            "/v1/apply",
            &plaintext,
            "[app.web]\nimage = 'test:v1'",
            Some(&lease.lease_id)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let job = "[job.batch]\nimage = 'test:v1'";
    assert_eq!(
        post_authenticated(
            app.clone(),
            "/v1/apply",
            &other_text,
            job,
            Some(&lease.lease_id)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // Without the lease, its namespace is closed to jobs.
    let unleased = format!(
        "[job.intruder]\nimage = 'test:v1'\nnamespace = '{}'",
        lease.namespace
    );
    assert_eq!(
        post_authenticated(app.clone(), "/v1/apply", &plaintext, &unleased, None)
            .await
            .0,
        StatusCode::CONFLICT
    );

    assert_eq!(
        post_authenticated(
            app.clone(),
            "/v1/apply",
            &plaintext,
            job,
            Some(&lease.lease_id)
        )
        .await
        .0,
        StatusCode::OK
    );
    let desired = council.desired_state().await;
    let job_id = crate::meat::AppId::new("batch", &lease.namespace);
    assert!(desired.test_leases[&lease.lease_id].resources.contains(
        &crate::testkit::lease::LeasedResource::Job {
            job_id: job_id.clone()
        }
    ));
    assert!(
        desired
            .task_arrays
            .deployment_owner("batch", &lease.namespace)
            .is_some(),
        "the leased job is a common deployment"
    );
    // The run finishes through the executor before the lease is released.
    // The same path as the settlement checks, so the same bound (#2801).
    tokio::time::timeout(SETTLEMENT_DEADLINE, async {
        loop {
            let arrays = council.desired_state().await.task_arrays;
            if arrays.jobs().runs().any(|(id, run)| {
                run.name == "batch"
                    && arrays.get(id).is_some_and(|record| {
                        record.state.summary().status
                            == crate::meat::task_array_state::TaskArrayStatus::Succeeded
                    })
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the leased run never succeeded");

    let path = format!("/v1/test/leases/{}", lease.lease_id);
    assert_eq!(
        delete_authenticated(app.clone(), &path, &other_text).await,
        StatusCode::FORBIDDEN
    );
    // A cancelled deployment owns its job until the leader settles it, so a
    // release can answer "pending" first; asking again finishes it, as the
    // lease reaper would.
    tokio::time::timeout(SETTLEMENT_DEADLINE, async {
        loop {
            let released = delete_authenticated(app.clone(), &path, &plaintext).await;
            match released {
                StatusCode::NO_CONTENT => break,
                StatusCode::ACCEPTED => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                other => panic!(
                    "lease release answered {other}: {:?}",
                    council
                        .desired_state()
                        .await
                        .test_leases
                        .get(&lease.lease_id)
                        .map(|lease| lease.state.clone())
                ),
            }
        }
    })
    .await
    .expect("the job lease never finished cleaning up");
    let desired = council.desired_state().await;
    assert!(!desired.test_leases.contains_key(&lease.lease_id));
    assert!(
        desired
            .task_arrays
            .deployments()
            .all(|(_, record)| record.cancelled() || record.completed),
        "cleanup cancels the leased deployment"
    );
    assert!(
        desired
            .task_arrays
            .jobs()
            .definition(&lease.namespace, "batch")
            .is_none()
    );
    shutdown.cancel();
    council.raft().shutdown().await.unwrap();
}

/// Standalone, the lease stays in the node's own store, and its cleanup
/// stops and forgets the jobs in the node's task arrays.
#[tokio::test]
async fn standalone_job_lease_owns_its_jobs_and_cleanup_forgets_them() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("leases.json");
    let store = crate::testkit::lease::LocalLeaseStore::open(path.clone())
        .await
        .unwrap();
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, arrays, shutdown) =
        setup_with_leases_council_and_arrays(vec![token], Some(store), None).await;
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/test/leases",
        &plaintext,
        r#"{"ttl_seconds":60,"scope":"node_jobs"}"#,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    assert!(lease.lease_id.starts_with("node-jobs-"));
    assert!(lease.namespace.starts_with("rbtest-node-"));
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/apply",
        &plaintext,
        r#"[job.batch]
image = "test:v1"
[job.scheduled]
image = "test:v1"
schedule = "* * * * *"
"#,
        Some(&lease.lease_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let reopened = crate::testkit::lease::LocalLeaseStore::open(path)
        .await
        .unwrap();
    let owned = reopened.get(&lease.lease_id).await.unwrap();
    assert_eq!(owned.resources.len(), 2);
    assert!(
        owned
            .resources
            .iter()
            .all(|resource| matches!(resource, crate::testkit::lease::LeasedResource::Job { .. }))
    );
    assert_eq!(
        crate::bun::task_array_leader::read_standalone(&arrays)
            .await
            .deployments()
            .count(),
        1
    );

    assert_eq!(
        delete_authenticated(
            app.clone(),
            &format!("/v1/test/leases/{}", lease.lease_id),
            &plaintext
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let after = crate::bun::task_array_leader::read_standalone(&arrays).await;
    assert!(
        after
            .deployments()
            .all(|(_, record)| record.cancelled() || record.completed)
    );
    for name in ["batch", "scheduled"] {
        assert!(after.jobs().definition(&lease.namespace, name).is_none());
    }
    assert_eq!(
        get_authenticated(
            app,
            &format!("/v1/test/leases/{}", lease.lease_id),
            &plaintext
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    shutdown.cancel();
}

#[tokio::test]
async fn lease_reads_forward_user_authority_and_refuse_an_isolated_leader() {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};
    use crate::council::{CouncilNode, CouncilResponse, RaftRequest};
    let network = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    let mut listeners = Vec::new();
    let mut members = std::collections::BTreeMap::new();
    for id in 1..=3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        members.insert(
            id,
            CouncilNodeInfo {
                addr: std::net::SocketAddr::new(address.ip(), address.port() - 3),
                name: format!("node-{id}"),
            },
        );
        listeners.push(listener);
        let node = Arc::new(
            CouncilNode::new(
                id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(id, network.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        network.register(id, &node).await;
        nodes.push(node);
    }
    nodes[0].initialize(members).await.unwrap();
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let (owner, owner_key) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (stranger, stranger_key) =
        named_user_token("stranger", crate::sesame::types::ApiRole::Deployer);
    let now = crate::testkit::lease::now_unix_millis();
    let lease = crate::testkit::lease::TestLease::new(
        "read-quorum".into(),
        crate::sesame::auth::authenticate(&owner_key, std::slice::from_ref(&owner))
            .unwrap()
            .principal_id,
        owner.name.clone(),
        "rbtest-read-quorum".into(),
        now,
        now + 60_000,
    )
    .unwrap();
    assert!(!matches!(
        nodes[0]
            .write(RaftRequest::TestLeaseCreate(lease))
            .await
            .unwrap(),
        CouncilResponse::Refused { .. }
    ));
    let leader_port = listeners[0].local_addr().unwrap().port();
    let mut routers = Vec::new();
    let mut stops = Vec::new();
    let mut servers = Vec::new();
    for (node, listener) in nodes.iter().zip(listeners) {
        let (commands, _receiver) = mpsc::channel(4);
        let store = crate::sesame::auth::new_token_store();
        *store.write().await = vec![owner.clone(), stranger.clone()];
        let router = router(
            commands,
            None,
            None,
            None,
            None,
            None,
            Some(node.clone()),
            Some(store),
            Some("internal".into()),
            None,
            None,
            None,
            leader_port,
            None,
        );
        let stop = CancellationToken::new();
        routers.push(router.clone());
        let cancelled = stop.clone();
        servers.push(tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { cancelled.cancelled().await })
                .await
                .unwrap();
        }));
        stops.push(stop);
    }
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while nodes[1].current_leader().await != Some(1) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let path = "/v1/test/leases/read-quorum";
    assert_eq!(
        get_authenticated(routers[1].clone(), path, &owner_key)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        get_authenticated(routers[1].clone(), path, &stranger_key)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let looped = routers[1]
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(path)
                .header("authorization", format!("Bearer {owner_key}"))
                .header("x-reliaburger-lease-forwarded", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(looped.status(), StatusCode::SERVICE_UNAVAILABLE);
    network.partition(1, 2).await;
    network.partition(1, 3).await;
    // The old leader still knows the record and believes it leads. Without
    // quorum, neither presence nor absence is cleanup evidence.
    for path in [path, "/v1/test/leases/missing"] {
        assert_eq!(
            get_authenticated(routers[0].clone(), path, &owner_key)
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(
        get_authenticated(routers[0].clone(), "/v1/placements/worker", "internal")
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    for stop in stops {
        stop.cancel();
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
    for server in servers {
        server.await.unwrap();
    }
}

/// One request the fake leader received: path with its query, bearer,
/// whether it carried the leader-forwarded marker, body.
pub(super) type SeenAtLeader = (String, Option<String>, bool, String);

/// Serve a fake leader API on `listener` that accepts every request and
/// records what it saw.
pub(super) fn serve_recording_leader(
    listener: tokio::net::TcpListener,
) -> Arc<tokio::sync::Mutex<Vec<SeenAtLeader>>> {
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let leader = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let recorder = recorder.clone();
        async move {
            // The query too: a forward that drops `?force=true` changes
            // what the leader does.
            let path = request
                .uri()
                .path_and_query()
                .map_or_else(|| request.uri().path().to_string(), |path| path.to_string());
            let bearer = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(String::from);
            let looped = request.headers().contains_key(LEADER_FORWARDED_HEADER);
            let body = request.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8_lossy(&body).to_string();
            recorder.lock().await.push((path, bearer, looped, body));
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "status": "recorded by the leader" })),
            )
        }
    });
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    seen
}

/// An in-memory council with `voters` voters, led by node 1.
pub(super) async fn council_of(voters: u64) -> Vec<Arc<crate::council::CouncilNode>> {
    council_and_network(voters).await.0
}

/// An in-memory council with `voters` voters, led by node 1, and the
/// network that joins them, so a test can cut and heal links.
async fn council_and_network(
    voters: u64,
) -> (
    Vec<Arc<crate::council::CouncilNode>>,
    crate::council::network::InMemoryRaftRouter,
) {
    council_and_network_keyed(voters, None).await
}

/// [`council_and_network`], with node 1 holding `wrapping_ikm`, so the
/// leader can unwrap the CA keys a test seeds.
async fn council_and_network_keyed(
    voters: u64,
    wrapping_ikm: Option<[u8; 32]>,
) -> (
    Vec<Arc<crate::council::CouncilNode>>,
    crate::council::network::InMemoryRaftRouter,
) {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};

    let network = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    let mut members = std::collections::BTreeMap::new();
    for id in 1..=voters {
        members.insert(
            id,
            CouncilNodeInfo {
                addr: std::net::SocketAddr::from(([127, 0, 0, 1], 7000 + id as u16)),
                name: format!("node-{id}"),
            },
        );
        let node = Arc::new(
            CouncilNode::new(
                id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(id, network.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                if id == 1 { wrapping_ikm } else { None },
            )
            .await
            .unwrap(),
        );
        network.register(id, &node).await;
        nodes.push(node);
    }
    nodes[0].initialize(members).await.unwrap();
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while nodes[0].current_leader().await.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    (nodes, network)
}

/// The appliance lab's two-node cluster (#259): start and a cluster
/// rollback read the council's configured voters from Raft, and two of
/// them can never roll, so both handlers refuse with a 409.
#[tokio::test]
async fn a_two_voter_council_refuses_to_roll_and_three_voters_can() {
    let pair = council_of(2).await;
    let refusal = check_council_can_roll(&pair[0]).expect_err("two voters must be refused");
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(refusal.into_body(), 4096)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("council of 2 voters") && body.contains("at least three voters"),
        "{body}"
    );
    for node in pair {
        node.shutdown().await.unwrap();
    }

    let trio = council_of(3).await;
    assert!(check_council_can_roll(&trio[0]).is_ok());
    for node in trio {
        node.shutdown().await.unwrap();
    }
}

/// An OS rollout updates council members one at a time too. On two voters
/// the rollout planner never finds the headroom to take one down, so the
/// rollout would sit pending for ever: start refuses it instead, with the
/// same reason a bun upgrade gives.
#[tokio::test]
async fn an_os_rollout_on_a_two_voter_council_is_refused_at_start() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let pair = council_of(2).await;
    let app = router_over(pair[0].clone(), admin);
    let (status, reply) = send_bounded(
        app,
        "POST",
        "/v1/os/rollout/start",
        &admin_key,
        r#"{"version":"2026.42.0","channel_url":"https://example/os-channel.json"}"#,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert!(
        reply.contains("council of 2 voters") && reply.contains("at least three voters"),
        "{reply}"
    );
    for node in pair {
        node.shutdown().await.unwrap();
    }
}

/// A bun upgrade and an OS rollout both restart nodes, so the state machine
/// never lets one start while the other runs. The start and rollback
/// handlers must say so with a 409, not answer 202 for a run that was
/// never recorded.
#[tokio::test]
async fn an_upgrade_or_rollback_during_an_os_rollout_is_refused() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let trio = council_of(3).await;
    let rollout = crate::os::rollout::plan(
        "os-1",
        "2026.42.0",
        "https://example/os-channel.json",
        "node-1",
        vec![(
            "node-1".into(),
            "127.0.0.1:7001".into(),
            true,
            "2026.41.0".into(),
        )],
        0,
    );
    trio[0]
        .write(crate::council::types::RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        })
        .await
        .unwrap();
    let node = r#"{"node_id":"node-1","address":"127.0.0.1:7001","role":"Leader"}"#;
    let start = format!(
        r#"{{"target_version":"v0.2.0","binaries":[{{"platform":"linux-x86_64","sha256":"{}","embedded_signature":"c2ln"}}],"registry_address":"127.0.0.1:7001","nodes":[{node}]}}"#,
        "a".repeat(64)
    );
    let rollback = format!(r#"{{"target_version":"v0.1.0","nodes":[{node}]}}"#);
    let app = router_over(trio[0].clone(), admin);
    for (uri, body) in [
        ("/v1/upgrade/start", start),
        ("/v1/upgrade/cluster-rollback", rollback),
    ] {
        let (status, reply) = send_bounded(app.clone(), "POST", uri, &admin_key, &body, &[]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {reply}");
        assert!(reply.contains("OS rollout os-1"), "{uri}: {reply}");
    }
    // A rollout that starts after the handler looked: the refused write
    // is a 409 too.
    let upgrade = crate::upgrade::types::ClusterUpgradeState {
        upgrade_id: "up-1".into(),
        target_version: "v0.2.0".parse().unwrap(),
        binaries: Vec::new(),
        parallel: 1,
        direction: crate::upgrade::types::UpgradeDirection::Upgrade,
        phase: crate::upgrade::types::ClusterUpgradePhase::Preparing,
        registry_address: String::new(),
        allow_downgrade: false,
        nodes: vec![],
    };
    let refused = super::upgrade::record_upgrade_start(
        &trio[0],
        upgrade,
        None,
        serde_json::json!({ "status": "starting" }),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(trio[0].desired_state().await.active_upgrade.is_none());
    for node in trio {
        node.shutdown().await.unwrap();
    }
}

/// A three-node council led by node 1, whose API is a fake that records
/// every request and accepts it. Returns node 2's real router (a
/// follower) with `token` in its store, what the leader has seen, and
/// the council nodes to shut down.
async fn follower_of_a_recording_leader(
    token: crate::sesame::types::ApiToken,
) -> (
    Router,
    Arc<tokio::sync::Mutex<Vec<SeenAtLeader>>>,
    Vec<Arc<crate::council::CouncilNode>>,
) {
    follower_with_history_of_a_recording_leader(token, None).await
}

/// [`follower_of_a_recording_leader`], with `history` as the follower's
/// own deploy records.
async fn follower_with_history_of_a_recording_leader(
    token: crate::sesame::types::ApiToken,
    history: Option<Arc<RwLock<crate::bun::agent::DeployHistory>>>,
) -> (
    Router,
    Arc<tokio::sync::Mutex<Vec<SeenAtLeader>>>,
    Vec<Arc<crate::council::CouncilNode>>,
) {
    let leader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = leader_listener.local_addr().unwrap().port();
    let seen = serve_recording_leader(leader_listener);
    let (follower, nodes) = follower_of_the_leader_api_on(token, history, leader_port).await;
    (follower, seen, nodes)
}

/// Three in-memory council nodes, node 1 leading, none of them seeded with
/// the cluster's security state. Without gossip, a follower finds the
/// leader's API at its Raft IP (127.0.0.1) and the cluster's API port.
async fn three_council_nodes() -> Vec<Arc<crate::council::CouncilNode>> {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};

    let network = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    let mut members = std::collections::BTreeMap::new();
    for id in 1..=3 {
        // Without gossip, a follower finds the leader's API at its Raft
        // IP and the cluster's API port.
        members.insert(
            id,
            CouncilNodeInfo {
                addr: std::net::SocketAddr::from(([127, 0, 0, 1], 7000 + id as u16)),
                name: format!("node-{id}"),
            },
        );
        let node = Arc::new(
            CouncilNode::new(
                id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(id, network.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        network.register(id, &node).await;
        nodes.push(node);
    }
    nodes[0].initialize(members).await.unwrap();
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while nodes[1].current_leader().await != Some(1) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    nodes
}

/// A three-node council led by node 1, whose API is whatever listens on
/// `leader_port`. Returns node 2's real router (a follower) with `token` in
/// its store and `history` as its deploy records, and the council nodes to
/// shut down.
async fn follower_of_the_leader_api_on(
    token: crate::sesame::types::ApiToken,
    history: Option<Arc<RwLock<crate::bun::agent::DeployHistory>>>,
    leader_port: u16,
) -> (Router, Vec<Arc<crate::council::CouncilNode>>) {
    let nodes = three_council_nodes().await;
    let follower = follower_router_on(&nodes, token, history, leader_port).await;
    (follower, nodes)
}

/// Node 2's router over `nodes`, as [`follower_of_the_leader_api_on`]
/// builds it, for a test that needs the council up before it makes its
/// token.
async fn follower_router_on(
    nodes: &[Arc<crate::council::CouncilNode>],
    token: crate::sesame::types::ApiToken,
    history: Option<Arc<RwLock<crate::bun::agent::DeployHistory>>>,
    leader_port: u16,
) -> Router {
    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![token];
    router(
        commands,
        None,
        None,
        history,
        None,
        None,
        Some(nodes[1].clone()),
        Some(store),
        Some("internal".into()),
        None,
        None,
        None,
        leader_port,
        None,
    )
}

/// #1442: a follower forwards stop, delete and release as the caller, not
/// as its own service identity, so the leader checks the app's owner
/// against its own desired state and the caller's token. A follower's
/// replica can lag a claim, and the leader used to wave the forwarded
/// request through as the system principal.
#[tokio::test]
async fn a_follower_forwards_app_changes_to_the_leader_with_the_callers_token() {
    let (deployer, deployer_key) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (follower, seen, nodes) = follower_of_a_recording_leader(deployer).await;
    let calls = [
        "/v1/stop/db/pg",
        "/v1/delete/db/pg",
        "/v1/delete/db/pg?force=true",
        "/v1/release/db/pg",
    ];
    for path in calls {
        let (status, reply) =
            send_bounded(follower.clone(), "POST", path, &deployer_key, "", &[]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{path}: {reply}");
    }
    let seen = seen.lock().await.clone();
    assert_eq!(seen.len(), calls.len(), "{seen:?}");
    assert!(
        seen.iter().all(|(_, bearer, marked, _)| *marked
            && bearer.as_deref() == Some(format!("Bearer {deployer_key}").as_str())),
        "each forward carries the caller's token and the forwarded mark: {seen:?}"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// A follower forwards a lease read with the lease id as one encoded path
/// segment. An id holding `\` and `..` reaches the leader as a lease read,
/// never as another route, and one holding a tab or newline, which a URL
/// parser would drop, is refused before anything is sent.
#[tokio::test]
async fn a_follower_forwards_a_lease_id_as_one_path_segment() {
    let (deployer, deployer_key) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (follower, seen, nodes) = follower_of_a_recording_leader(deployer).await;

    let (status, body) = get_authenticated(
        follower.clone(),
        "/v1/test/leases/..%5C..%5Ctoken%5Clist",
        &deployer_key,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let paths: Vec<String> = seen
        .lock()
        .await
        .iter()
        .map(|(path, ..)| path.clone())
        .collect();
    assert_eq!(paths, ["/v1/test/leases/..%5C..%5Ctoken%5Clist"]);

    for path in [
        "/v1/test/leases/.%09.",
        "/v1/test/leases/.%0A.",
        "/v1/test/leases/lease%0D",
    ] {
        let (status, body) = get_authenticated(follower.clone(), path, &deployer_key).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{path}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    assert_eq!(seen.lock().await.len(), 1, "a refused id reaches no leader");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// Every request a node forwards or relays for a person carries the
/// person's credential and the forwarded-for-user mark, which node-only
/// routes refuse.
#[test]
fn a_forwarded_request_carries_the_callers_credential_and_the_mark() {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_static("Bearer rbrg_person"),
    );
    let client = crate::cluster::ClusterHttp::plaintext();
    let request = copy_forwarded_auth(
        client.client().get("http://127.0.0.1:1/v1/status"),
        &headers,
    )
    .build()
    .unwrap();
    assert_eq!(
        request.headers().get(FORWARDED_FOR_USER_HEADER).unwrap(),
        "1"
    );
    assert_eq!(
        request.headers().get("authorization").unwrap(),
        "Bearer rbrg_person"
    );
}

/// A follower forwards a rollback to the leader whole, before it reads
/// anything, and the leader picks the target from its own state. The
/// follower's replica can lag a deploy that has committed: a target picked
/// there went back two versions instead of one. It goes as the caller,
/// bearer and all, so the leader audits it under the caller's token name
/// and a policy sees the caller's role, not the follower's service
/// identity (#1310).
#[tokio::test]
async fn a_follower_forwards_a_rollback_to_the_leader_before_choosing_its_target() {
    let (deployer, deployer_key) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    // The follower's own records would choose nginx:1.26. It must not
    // choose at all.
    let deployed = |id: u64, image: &str| DeployHistoryEntry {
        id: crate::meat::deploy_types::DeployId(id),
        created_at: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(id),
        spec: Some(Box::new(
            toml::from_str(&format!("image = \"{image}\"")).unwrap(),
        )),
        ..sample_history_entry(image)
    };
    let history = Arc::new(RwLock::new(
        vec![deployed(1, "nginx:1.26"), deployed(2, "nginx:1.27")]
            .into_iter()
            .collect::<crate::bun::agent::DeployHistory>(),
    ));
    let (follower, seen, nodes) =
        follower_with_history_of_a_recording_leader(deployer, Some(history)).await;

    for path in [
        "/v1/rollback/web/default",
        "/v1/rollback/web/default?force=true",
    ] {
        let (status, reply) =
            send_bounded(follower.clone(), "POST", path, &deployer_key, "", &[]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{path}: {reply}");
        assert!(reply.contains("recorded by the leader"), "{reply}");
    }

    let seen = seen.lock().await.clone();
    assert_eq!(
        seen.iter()
            .map(|(path, ..)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/v1/rollback/web/default",
            "/v1/rollback/web/default?force=true"
        ],
        "the leader resolves the rollback itself, not an apply of the follower's \
         pick, and `force` reaches it"
    );
    for (_, bearer, marked, body) in &seen {
        assert_eq!(
            bearer.as_deref(),
            Some(format!("Bearer {deployer_key}").as_str()),
            "the leader must see the caller's token"
        );
        assert!(marked, "a forwarded rollback carries the forwarded mark");
        assert!(body.is_empty(), "the follower chose no spec: {body}");
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// A follower forwards a scale to the leader whole, body and `force`
/// included, as the caller: the leader reads the spec it changes from its
/// own state, which a follower's replica can lag (#2176).
#[tokio::test]
async fn a_follower_forwards_a_scale_to_the_leader_with_its_body() {
    let (deployer, deployer_key) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (follower, seen, nodes) = follower_of_a_recording_leader(deployer).await;
    let body = r#"{"replicas":3}"#;
    for path in ["/v1/scale/web/default", "/v1/scale/web/default?force=true"] {
        let (status, reply) =
            send_bounded(follower.clone(), "POST", path, &deployer_key, body, &[]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{path}: {reply}");
    }
    let seen = seen.lock().await.clone();
    assert_eq!(
        seen.iter()
            .map(|(path, ..)| path.as_str())
            .collect::<Vec<_>>(),
        ["/v1/scale/web/default", "/v1/scale/web/default?force=true"]
    );
    for (_, bearer, marked, forwarded) in &seen {
        assert_eq!(
            bearer.as_deref(),
            Some(format!("Bearer {deployer_key}").as_str())
        );
        assert!(marked);
        assert_eq!(forwarded, body);
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// A scale's progress stream ends once the token that started it expires,
/// as apply's and rollback's do (#2399), with the farewell that says the
/// scale carries on (#2526). The leader here streams for ever, so only the
/// credential check can end the follower's answer.
///
/// The token is made once the council is up, so its two seconds are spent
/// on the request, not on an election a busy host can make slow (#2955).
#[tokio::test]
async fn a_scale_progress_stream_ends_once_its_token_expires() {
    let leader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = leader_listener.local_addr().unwrap().port();
    let leader = axum::Router::new().fallback(|| async {
        let first = futures_util::stream::once(async {
            Ok::<_, std::convert::Infallible>(
                axum::response::sse::Event::default()
                    .data(r#"{"type":"progress","message":"web: committed"}"#),
            )
        });
        Sse::new(first.chain(futures_util::stream::pending())).into_response()
    });
    tokio::spawn(async move { axum::serve(leader_listener, leader).await.unwrap() });
    let nodes = three_council_nodes().await;
    let created = crate::sesame::token::create_token(
        "brief",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope::default(),
        Some(std::time::SystemTime::now() + std::time::Duration::from_secs(2)),
    )
    .unwrap();
    let follower = follower_router_on(&nodes, created.token.clone(), None, leader_port).await;

    let request = axum::http::Request::post("/v1/scale/web/default")
        .header("authorization", format!("Bearer {}", created.plaintext))
        .extension(axum::extract::ConnectInfo(
            "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
        ))
        .body(Body::from(r#"{"replicas":3}"#))
        .unwrap();
    let response = follower.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        response.into_body().collect(),
    )
    .await
    .expect("the scale stream outlived its expired token")
    .unwrap()
    .to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("web: committed"), "{text}");
    assert!(
        text.contains(crate::sesame::auth::CREDENTIAL_ENDED_MESSAGE),
        "{text}"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_follower_forwards_upgrade_control_calls_to_the_leader_with_the_callers_token() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (follower, seen, nodes) = follower_of_a_recording_leader(admin).await;

    let calls = [
        ("/v1/upgrade/start", r#"{"target_version":"v0.2.0"}"#),
        ("/v1/upgrade/resume", ""),
        ("/v1/upgrade/abort", ""),
        (
            "/v1/upgrade/cluster-rollback",
            r#"{"target_version":"v0.1.0"}"#,
        ),
        (
            "/v1/os/rollout/start",
            r#"{"version":"2026.42.0","channel_url":"https://example/os-channel.json"}"#,
        ),
        ("/v1/os/rollout/resume", ""),
        ("/v1/os/rollout/abort", ""),
    ];
    for (path, body) in calls {
        let (status, reply) =
            post_authenticated(follower.clone(), path, &admin_key, body, None).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "{path}: {}",
            String::from_utf8_lossy(&reply)
        );
        assert!(
            String::from_utf8_lossy(&reply).contains("recorded by the leader"),
            "{path} was answered by the follower"
        );
    }
    let seen = seen.lock().await.clone();
    let expected: Vec<SeenAtLeader> = calls
        .iter()
        .map(|(path, body)| {
            (
                path.to_string(),
                Some(format!("Bearer {admin_key}")),
                true,
                body.to_string(),
            )
        })
        .collect();
    assert_eq!(seen, expected);
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_follower_checks_upgrade_authority_and_never_forwards_twice() {
    let (reader, reader_key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (follower, seen, nodes) = follower_of_a_recording_leader(reader).await;

    let (status, _) =
        post_authenticated(follower.clone(), "/v1/upgrade/abort", &reader_key, "", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A request another node already forwarded, arriving at a node that
    // isn't the leader either: the two disagree about who leads.
    let looped = follower
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/upgrade/abort")
                .header("authorization", "Bearer internal")
                .header(UPGRADE_FORWARDED_HEADER, "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(looped.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(seen.lock().await.is_empty(), "nothing reaches the leader");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_worker_outside_raft_forwards_upgrade_calls_to_the_leader_gossip_names() {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_api = listener.local_addr().unwrap();
    let seen = serve_recording_leader(listener);
    // Never initialised and never added: its own Raft knows no leader.
    let worker = Arc::new(
        CouncilNode::new(
            9,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(9, InMemoryRaftRouter::new()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    let (_directory_tx, directory_rx) =
        tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: crate::meat::NodeId::new("node-1"),
                term: 1,
                recovery_epoch: 0,
                api_address: leader_api,
                reporting_address: leader_api,
            }),
            ..Default::default()
        });
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![admin];
    let router = |directory: Option<LeaderDirectory>| {
        let app = router(
            commands.clone(),
            None,
            None,
            None,
            None,
            None,
            Some(worker.clone()),
            Some(store.clone()),
            Some("internal".into()),
            None,
            None,
            None,
            // No Raft leader to take an address from: only the
            // directory knows where the leader's API is.
            1,
            None,
        );
        match directory {
            Some(directory) => app.layer(axum::Extension(directory)),
            None => app,
        }
    };

    let (status, _) =
        post_authenticated(router(None), "/v1/upgrade/abort", &admin_key, "", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let (status, reply) = post_authenticated(
        router(Some(LeaderDirectory(directory_rx))),
        "/v1/upgrade/abort",
        &admin_key,
        "",
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&reply)
    );
    let seen = seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/v1/upgrade/abort");
    assert_eq!(seen[0].1, Some(format!("Bearer {admin_key}")));
    worker.shutdown().await.unwrap();
}

/// A three-node council whose node 1 still names itself the leader but has
/// lost its quorum: a restored leader during the startup recovery probe, or a
/// leader cut off from its followers (#1069). Returns node 1's router with
/// `tokens` in its store, a count of the connections made to node 1's own API
/// address, and the council nodes to shut down.
async fn router_of_a_leader_without_quorum(
    tokens: Vec<crate::sesame::types::ApiToken>,
) -> (
    Router,
    Arc<std::sync::atomic::AtomicUsize>,
    Vec<Arc<crate::council::CouncilNode>>,
) {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};

    // Node 1's own API address. Anything that connects here is node 1
    // talking to itself.
    let own_api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let own_port = own_api.local_addr().unwrap().port();
    let self_connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = self_connections.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = own_api.accept().await {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(stream);
        }
    });

    let network = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    let mut members = std::collections::BTreeMap::new();
    for id in 1..=3 {
        members.insert(
            id,
            CouncilNodeInfo {
                addr: std::net::SocketAddr::from(([127, 0, 0, 1], 7000 + id as u16)),
                name: format!("node-{id}"),
            },
        );
        let node = Arc::new(
            CouncilNode::new(
                id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(id, network.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        network.register(id, &node).await;
        nodes.push(node);
    }
    nodes[0].initialize(members).await.unwrap();
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    network.partition(1, 2).await;
    network.partition(1, 3).await;
    // Node 1 can never prove it leads now, so every request waits out the
    // whole confirmation window before its 503. A short window gives the
    // same answer: 14 calls at the production 3 s took 47 s, against
    // nextest's 60 s kill (#2955).
    nodes[0].cap_leader_confirmation(std::time::Duration::from_millis(300));
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        nodes[0].current_leader().await,
        Some(1),
        "node 1 still names itself the leader"
    );

    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    let app = router(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(nodes[0].clone()),
        Some(store),
        Some("internal".into()),
        None,
        None,
        None,
        own_port,
        None,
    );
    (app, self_connections, nodes)
}

/// Send one request with `bearer` and `extra` headers, giving up after 30 s
/// so a request that loops fails the test instead of hanging it.
async fn send_bounded(
    app: Router,
    method: &str,
    uri: &str,
    bearer: &str,
    body: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, String) {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"));
    if uri != "/v1/apply" && !body.is_empty() {
        request = request.header("content-type", "application/json");
    }
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        app.oneshot(request.body(Body::from(body.to_string())).unwrap()),
    )
    .await
    .unwrap_or_else(|_| panic!("{method} {uri} didn't answer in 30 s"))
    .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).to_string())
}

/// A leader-only call from each family a follower forwards to the leader.
const LEADER_ONLY_CALLS: &[(&str, &str, &str)] = &[
    ("POST", "/v1/apply", "[app.web]\nimage = \"x:1\"\n"),
    ("POST", "/v1/stop/web/default", ""),
    (
        "POST",
        "/v1/batch",
        r#"{"jobs":[{"name":"render","namespace":"default","spec":{"image":"x:1","command":["true"]}}]}"#,
    ),
    ("GET", "/v1/batch/1", ""),
    ("GET", "/v1/batch/summaries", ""),
    (
        "POST",
        "/v1/upgrade/start",
        r#"{"target_version":"v0.2.0"}"#,
    ),
    ("POST", "/v1/upgrade/abort", ""),
    ("GET", "/v1/diagnostics/apps", ""),
    ("GET", "/v1/diagnostics/rollouts", ""),
    ("GET", "/v1/apps/web/default/spec", ""),
    ("POST", "/v1/batch/1/cancel", ""),
    ("GET", "/v1/batch/1/results", ""),
    ("GET", "/v1/batch/1/tasks/0/logs", ""),
    ("POST", "/v1/secret/rotate", ""),
];

/// A run's cancel, results and task logs: a node that doesn't hold the run
/// must ask the leader, not answer "not found" from its own replica (#1192).
const RUN_CALLS: &[(&str, &str)] = &[
    ("POST", "/v1/batch/1/cancel"),
    ("GET", "/v1/batch/1/results"),
    ("GET", "/v1/batch/1/tasks/0/logs"),
];

/// Node 2's router over `council`, with `token` in its store.
fn router_over(
    council: Arc<crate::council::CouncilNode>,
    token: crate::sesame::types::ApiToken,
) -> Router {
    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    store.try_write().unwrap().push(token);
    router(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        Some(store),
        Some("internal".into()),
        None,
        None,
        None,
        0,
        None,
    )
}

#[tokio::test]
async fn a_follower_without_the_run_forwards_cancel_results_and_logs_to_the_leader() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (follower, seen, nodes) = follower_of_a_recording_leader(admin).await;

    // The follower's replica has no run 1; only the leader can say.
    for (method, path) in RUN_CALLS {
        let (status, reply) =
            send_bounded(follower.clone(), method, path, &admin_key, "", &[]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{method} {path}: {reply}");
        assert!(reply.contains("recorded by the leader"), "{path}: {reply}");
    }
    let seen = seen.lock().await.clone();
    // The results forward adds its own paging query; the route is what
    // this test is about.
    assert_eq!(
        seen.iter()
            .map(|(path, ..)| path.split('?').next().unwrap_or(path))
            .collect::<Vec<_>>(),
        RUN_CALLS.iter().map(|(_, path)| *path).collect::<Vec<_>>()
    );
    assert!(
        seen.iter().all(|(_, bearer, marked, _)| *marked
            && bearer.as_deref() == Some(format!("Bearer {admin_key}").as_str())),
        "each forward carries the caller's token and the forwarded mark: {seen:?}"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #2763: why a run waits on withheld nodes is worked out at read time
/// from what only the leader holds (the nodes' views and readiness
/// reports), so a follower asks the leader for the run list rather than
/// answering from its own replica.
#[tokio::test]
async fn a_follower_forwards_the_run_list_to_the_leader() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (follower, seen, nodes) = follower_of_a_recording_leader(admin).await;

    let (status, reply) = send_bounded(
        follower.clone(),
        "GET",
        "/v1/batch/summaries",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert!(reply.contains("recorded by the leader"), "{reply}");
    let seen = seen.lock().await.clone();
    assert_eq!(
        seen.iter()
            .map(|(path, ..)| path.as_str())
            .collect::<Vec<_>>(),
        vec!["/v1/batch/summaries"]
    );
    assert!(
        seen.iter().all(|(_, bearer, marked, _)| *marked
            && bearer.as_deref() == Some(format!("Bearer {admin_key}").as_str())),
        "the forward carries the caller's token and the forwarded mark: {seen:?}"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_node_with_no_leader_or_a_closed_fence_answers_run_calls_503_not_404() {
    use crate::council::CouncilNode;
    use crate::council::fence::RecoveryFence;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo, RecoveryClaim};

    async fn council(initialised: bool, fence: RecoveryFence) -> Arc<CouncilNode> {
        let network = InMemoryRaftRouter::new();
        let node = CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, network.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        network.register(1, &node).await;
        if initialised {
            let info = CouncilNodeInfo::new("127.0.0.1:9444".parse().unwrap(), "node-1");
            node.initialize(std::collections::BTreeMap::from([(1, info)]))
                .await
                .unwrap();
            tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
                while !node.is_leader().await {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }
        Arc::new(node.with_recovery_fence(fence))
    }

    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    // Back from a whole-cluster stop before any election: no leader known.
    let leaderless = council(false, RecoveryFence::serving(0)).await;
    // A leader whose recovery fence a newer epoch closed.
    let fence = RecoveryFence::serving(0);
    let fenced = council(true, fence.clone()).await;
    fence.observe_peer(RecoveryClaim { epoch: 1, id: None });

    for node in [leaderless, fenced] {
        let app = router_over(node.clone(), admin.clone());
        for (method, path) in RUN_CALLS {
            let (status, reply) =
                send_bounded(app.clone(), method, path, &admin_key, "", &[]).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{method} {path}: {reply}"
            );
        }
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_confirmed_leader_answers_404_for_a_run_it_does_not_hold() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let nodes = council_of(1).await;
    let app = router_over(nodes[0].clone(), admin);
    for (method, path) in RUN_CALLS {
        let (status, reply) = send_bounded(app.clone(), method, path, &admin_key, "", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {reply}");
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// A request path, its body and the extra headers it carries.
type Submission = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

/// Job and task-array submissions a settled leader must serve after one
/// heartbeat round its followers answer late. The runs submission carries
/// the forwarded marker, as it does when a follower sent it on (#1253).
const JOB_SUBMISSIONS: &[Submission] = &[
    (
        "/v1/batch/array",
        r#"{"name":"bulk","namespace":"default","template":{"runtime":"process","exec":"/bin/true"},"spec":{"count":1}}"#,
        &[],
    ),
    (
        "/v1/batch/manifest",
        r#"{"name":"mixed","namespace":"default","cohort":[{"name":"small","count":1,"template":{"runtime":"process","exec":"/bin/true"}}]}"#,
        &[],
    ),
    (
        "/v1/jobs/runs",
        r#"{"name":"nightly","namespace":"ops","definition":{"template":{"runtime":"process","exec":"/bin/true"},"cron":{"expression":"0 0 1 1 *"}}}"#,
        &[(super::LEADER_FORWARDED_HEADER, "1")],
    ),
];

#[tokio::test]
async fn a_settled_leader_accepts_job_submissions_after_its_quorum_misses_a_heartbeat_round() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (nodes, network) = council_and_network(3).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Slow heartbeats, not a lost leader: the followers must not depose it
    // while it can't reach them.
    for node in &nodes {
        node.hold_elections_until(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }
    let app = router_over(nodes[0].clone(), admin);

    for (path, body, extra) in JOB_SUBMISSIONS {
        network.partition(1, 2).await;
        network.partition(1, 3).await;
        // One confirmation round can't reach a quorum.
        assert!(!nodes[0].is_leader().await);
        let healer = heal_once_the_quorum_is_awaited(&network, &nodes[0]);
        let (status, reply) =
            send_bounded(app.clone(), "POST", path, &admin_key, body, extra).await;
        heal_now(healer, &network).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{path}: {reply}");
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// Heal `network` once a request to `leader` is waiting on the quorum: a
/// confirmation round it must retry, or a write it can't commit yet. It
/// used to heal after a fixed 300 ms, which a busy host could stretch past
/// the request's whole 3 s budget, or which could land before the
/// request's first round and test nothing (#2955). The caller heals
/// anyway once the answer is in, so a request refused before it waited
/// doesn't leave this hanging.
fn heal_once_the_quorum_is_awaited(
    network: &crate::council::network::InMemoryRaftRouter,
    leader: &crate::council::CouncilNode,
) -> tokio::task::JoinHandle<()> {
    let network = network.clone();
    let mut waits = leader.quorum_waits();
    let before = *waits.borrow_and_update();
    tokio::spawn(async move {
        // A closed channel means the node is gone: heal anyway. The borrow
        // `wait_for` returns is dropped here, before the next await.
        let _ = waits.wait_for(|waits| *waits > before).await.map(drop);
        network.heal().await;
    })
}

/// Stop `healer` and heal `network` for good, once the request has its
/// answer.
async fn heal_now(
    healer: tokio::task::JoinHandle<()>,
    network: &crate::council::network::InMemoryRaftRouter,
) {
    healer.abort();
    let _ = healer.await;
    network.heal().await;
}

/// Send `method path` to a leader whose followers miss its first heartbeat
/// round: the links heal once the request waits on the quorum.
async fn send_while_heartbeats_lag(
    app: &Router,
    network: &crate::council::network::InMemoryRaftRouter,
    leader: &crate::council::CouncilNode,
    request: (&str, &str, &str),
    bearer: &str,
) -> (StatusCode, String) {
    let (method, path, body) = request;
    network.partition(1, 2).await;
    network.partition(1, 3).await;
    // One confirmation round can't reach a quorum.
    assert!(!leader.is_leader().await, "{method} {path}");
    let healer = heal_once_the_quorum_is_awaited(network, leader);
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {bearer}"));
    if path != "/v1/apply" && !body.is_empty() {
        request = request.header("content-type", "application/json");
    }
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        app.clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap()),
    )
    .await
    .unwrap_or_else(|_| panic!("{method} {path} didn't answer in 30 s"))
    .unwrap();
    heal_now(healer, network).await;
    let status = response.status();
    // A job apply streams its progress until the jobs finish, which these
    // never do: the status is what this test is about.
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        response.into_body().collect(),
    )
    .await
    .map(|body| String::from_utf8_lossy(&body.unwrap().to_bytes()).to_string())
    .unwrap_or_else(|_| "(still streaming)".to_string());
    (status, body)
}

// #1441: the batch, apply, replay, disable and stop routes confirm
// leadership the same way as the submissions above (#1253), but nothing
// tested them. A settled leader whose followers answer one round late must
// serve each, not refuse it with "can't confirm it with a quorum".
//
// #1393: the app routes (apply, stop, delete) decided with one round too, so
// the same lag refused them. They now confirm leadership like the job routes.
#[tokio::test]
async fn a_settled_leader_applies_stops_and_deletes_an_app_after_a_missed_heartbeat_round() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (nodes, network) = council_and_network(3).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for node in &nodes {
        node.hold_elections_until(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }
    let app = router_over(nodes[0].clone(), admin);
    let leader = nodes[0].as_ref();

    for (method, path, body) in [
        ("POST", "/v1/apply", "[app.web]\nimage = \"x:1\"\n"),
        ("POST", "/v1/stop/web/default", ""),
        ("POST", "/v1/delete/web/default", ""),
    ] {
        let (status, reply) =
            send_while_heartbeats_lag(&app, &network, leader, (method, path, body), &admin_key)
                .await;
        assert!(status.is_success(), "{method} {path}: {status} {reply}");
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

// #1393: the test-lease routes, a lease's test token and the build-sign
// request decided with one round as well, so the same lag refused them.
#[tokio::test]
async fn a_settled_leader_serves_test_leases_tokens_and_build_signs_after_a_missed_heartbeat_round()
{
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let service = "lagging-service-secret";
    let (nodes, network) = council_and_network(3).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for node in &nodes {
        node.hold_elections_until(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        Some(service.into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        None,
        Some(nodes[0].clone()),
    )
    .await;
    let leader = nodes[0].as_ref();

    let (status, reply) = send_while_heartbeats_lag(
        &app,
        &network,
        leader,
        ("POST", "/v1/test/leases", r#"{"ttl_seconds":60}"#),
        &admin_key,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create lease: {reply}");
    let lease: crate::testkit::lease::TestLease = serde_json::from_str(&reply).unwrap();

    let renew = format!("/v1/test/leases/{}/renew", lease.lease_id);
    let token = serde_json::json!({
        "name": format!("{}-ci", lease.namespace),
        "role": "deployer",
        "namespaces": [lease.namespace],
        "lease_id": lease.lease_id,
    })
    .to_string();
    let delete = format!("/v1/test/leases/{}", lease.lease_id);
    for (method, path, body) in [
        ("POST", renew.as_str(), r#"{"ttl_seconds":60}"#),
        ("POST", "/v1/token/create", token.as_str()),
        ("DELETE", delete.as_str(), ""),
    ] {
        let (status, reply) =
            send_while_heartbeats_lag(&app, &network, leader, (method, path, body), &admin_key)
                .await;
        assert!(status.is_success(), "{method} {path}: {status} {reply}");
    }

    // The build isn't running, so a leader that confirms it leads answers
    // 409; one that trusted the single round would answer 503.
    let (status, reply) = send_while_heartbeats_lag(
        &app,
        &network,
        leader,
        (
            "POST",
            "/v1/build/sign",
            r#"{"build_id":1,"namespace":"default","digests":[]}"#,
        ),
        service,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "build sign: {reply}");

    shutdown.cancel();
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

// #1937: the CA rotation routes read the security state with one round, so
// the same lag answered `relish ca rotate` with a 503. Prepare and begin now
// confirm leadership first; finalise only writes, and a write waits for its
// quorum rather than giving up after one round.
#[tokio::test]
async fn a_settled_leader_prepares_begins_and_finalises_a_ca_rotation_after_a_missed_heartbeat_round()
 {
    use crate::sesame::types::{CaRole, CertificateAuthority, SecurityState, SerialNumber};
    use base64::Engine as _;
    const IKM: [u8; 32] = [7; 32];
    let hierarchy = crate::sesame::ca::generate_ca_hierarchy("lagging", &IKM).unwrap();
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (nodes, network) = council_and_network_keyed(3, Some(IKM)).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // The operator holds the root key; the cluster never does.
    let security = SecurityState {
        certificate_authorities: vec![
            CertificateAuthority {
                private_key_wrapped: None,
                ..hierarchy.root.ca.clone()
            },
            hierarchy.node.ca.clone(),
            hierarchy.workload.ca.clone(),
            hierarchy.ingress.ca.clone(),
        ],
        next_serial: 10,
        ..SecurityState::default()
    };
    nodes[0]
        .write(crate::council::RaftRequest::SecurityStateInit(Box::new(
            security,
        )))
        .await
        .unwrap();
    for node in &nodes {
        node.hold_elections_until(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }
    let app = router_over(nodes[0].clone(), admin);
    let leader = nodes[0].as_ref();

    let (status, reply) = send_while_heartbeats_lag(
        &app,
        &network,
        leader,
        ("POST", "/v1/ca/rotation/prepare", r#"{"role":"Node"}"#),
        &admin_key,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "prepare: {reply}");
    let prepared: crate::sesame::ca_rotation::PreparedRotation =
        serde_json::from_str(&reply).unwrap();
    let certificate = crate::sesame::ca::sign_intermediate_csr(
        &base64::engine::general_purpose::STANDARD
            .decode(&prepared.csr_b64)
            .unwrap(),
        CaRole::Node,
        "lagging",
        SerialNumber(prepared.serial),
        &hierarchy.root.private_key_der,
        &hierarchy.root.ca.certificate_der,
    )
    .unwrap();
    let signed = serde_json::to_string(&crate::sesame::ca_rotation::SignedIntermediate {
        role: CaRole::Node,
        certificate_b64: base64::engine::general_purpose::STANDARD.encode(certificate),
    })
    .unwrap();

    let (status, reply) = send_while_heartbeats_lag(
        &app,
        &network,
        leader,
        ("POST", "/v1/ca/rotation/begin", signed.as_str()),
        &admin_key,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "begin: {reply}");

    // This council records no node leaves, so nothing still depends on the
    // old CA and finalising succeeds.
    let (status, reply) = send_while_heartbeats_lag(
        &app,
        &network,
        leader,
        ("POST", "/v1/ca/rotation/finalize", r#"{"role":"Node"}"#),
        &admin_key,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "finalise: {reply}");

    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

// #1937 on the 0.3.0 train: the workload signing-key rotation (#709) read
// the security state with one round after it had confirmed leadership. It
// now reads with `security_state_confirmed`, so the lag answers 200, not 503.
#[tokio::test]
async fn a_settled_leader_rotates_the_signing_key_after_a_missed_heartbeat_round() {
    const IKM: [u8; 32] = [9; 32];
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (nodes, network) = council_and_network_keyed(3, Some(IKM)).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let old = crate::sesame::oidc::generate_oidc_keypair("https://lagging", &IKM).unwrap();
    nodes[0]
        .write(crate::council::RaftRequest::SecurityStateInit(Box::new(
            crate::sesame::types::SecurityState {
                oidc_signing_config: Some(old.clone()),
                ..Default::default()
            },
        )))
        .await
        .unwrap();
    for node in &nodes {
        node.hold_elections_until(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }
    let app = router_over(nodes[0].clone(), admin);

    let (status, reply) = send_while_heartbeats_lag(
        &app,
        &network,
        nodes[0].as_ref(),
        ("POST", "/v1/identity/signing-key/rotate", ""),
        &admin_key,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rotate: {reply}");
    let rotated = nodes[0].security_state().await;
    assert_ne!(
        rotated.oidc_signing_config.as_ref().unwrap().key_id,
        old.key_id,
        "the signing key didn't change"
    );

    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_settled_leader_serves_batch_apply_replay_disable_and_stop_after_a_missed_heartbeat_round()
 {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (nodes, network) = council_and_network(3).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for node in &nodes {
        node.hold_elections_until(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }
    let app = router_over(nodes[0].clone(), admin);
    let leader = nodes[0].as_ref();

    // A scheduled definition, for disable and stop. Its first occurrence is
    // a year away, so it has no run yet; replay uses the batch below.
    let (status, reply) = send_bounded(
        app.clone(),
        "POST",
        "/v1/jobs/runs",
        &admin_key,
        r#"{"name":"nightly","namespace":"ops","definition":{"template":{"runtime":"process","exec":"/bin/true"},"cron":{"expression":"0 0 1 1 *"}}}"#,
        &[(super::LEADER_FORWARDED_HEADER, "1")],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");

    let batch = r#"{"jobs":[{"name":"render","namespace":"default","spec":{"image":"x:1","command":["true"]}}]}"#;
    let (status, reply) = send_while_heartbeats_lag(
        &app,
        &network,
        leader,
        ("POST", "/v1/batch", batch),
        &admin_key,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "POST /v1/batch: {reply}");
    let batch: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let batch = batch["batch_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("{reply}"));
    // The batch is a manifest; replay takes the run of its one cohort.
    let (_, reply) = send_bounded(
        app.clone(),
        "GET",
        &format!("/v1/batch/{batch}"),
        &admin_key,
        "",
        &[],
    )
    .await;
    let status: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let cohort = status["cohorts"][0]["batch_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("{reply}"));

    let calls: Vec<(&str, String, &str, StatusCode)> = vec![
        ("GET", format!("/v1/batch/{batch}"), "", StatusCode::OK),
        (
            "POST",
            "/v1/apply".into(),
            "[job.report]\nimage = \"test:v1\"\n",
            StatusCode::OK,
        ),
        // The batch has no worker of unknown fate, so the leader's state
        // machine refuses the replay: a 409 the leader decided itself, not
        // a 503 for want of a quorum.
        (
            "POST",
            format!("/v1/jobs/runs/{cohort}/replay"),
            r#"{"acknowledged":true,"node":"n9","grant_digest":"none"}"#,
            StatusCode::CONFLICT,
        ),
        (
            "POST",
            "/v1/jobs/definitions/nightly/ops/disable".into(),
            "",
            StatusCode::OK,
        ),
        (
            "POST",
            "/v1/stop/nightly/ops".into(),
            "",
            StatusCode::ACCEPTED,
        ),
    ];
    for (method, path, body, expected) in calls {
        let (status, reply) =
            send_while_heartbeats_lag(&app, &network, leader, (method, &path, body), &admin_key)
                .await;
        assert_eq!(status, expected, "{method} {path}: {reply}");
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_leader_without_quorum_answers_503_instead_of_forwarding_to_itself() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, self_connections, nodes) = router_of_a_leader_without_quorum(vec![admin]).await;

    for (method, path, body) in LEADER_ONLY_CALLS {
        let (status, reply) = send_bounded(app.clone(), method, path, &admin_key, body, &[]).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}: {reply}"
        );
    }
    // Node-to-node signing, which only the system principal may call.
    let (status, reply) = send_bounded(
        app.clone(),
        "POST",
        "/v1/build/sign",
        "internal",
        r#"{"build_id":1,"namespace":"default","digests":[]}"#,
        &[],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "build sign: {reply}"
    );

    let (_, reply) = send_bounded(
        app.clone(),
        "POST",
        "/v1/apply",
        &admin_key,
        "[app.web]\nimage = \"x:1\"\n",
        &[],
    )
    .await;
    assert!(
        reply.contains("can't confirm it with a quorum"),
        "the refusal says why: {reply}"
    );
    assert_eq!(
        self_connections.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the node never connected to its own API"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_follower_never_forwards_a_request_another_node_already_forwarded() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (follower, seen, nodes) = follower_of_a_recording_leader(admin).await;

    // A request that arrives already forwarded, at a node that isn't the
    // confirmed leader: two nodes disagree about who leads, and passing it
    // on again could start a loop.
    for (method, path, body) in LEADER_ONLY_CALLS {
        let (status, reply) = send_bounded(
            follower.clone(),
            method,
            path,
            &admin_key,
            body,
            &[(LEADER_FORWARDED_HEADER, "1")],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}: {reply}"
        );
    }
    assert!(seen.lock().await.is_empty(), "nothing reaches the leader");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_follower_marks_every_request_it_forwards_to_the_leader() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (follower, seen, nodes) = follower_of_a_recording_leader(admin).await;

    let forwarded = [
        ("POST", "/v1/apply", "[app.web]\nimage = \"x:1\"\n"),
        (
            "POST",
            "/v1/batch",
            r#"{"jobs":[{"name":"render","namespace":"default","spec":{"image":"x:1","command":["true"]}}]}"#,
        ),
        ("GET", "/v1/batch/1", ""),
        ("POST", "/v1/upgrade/abort", ""),
    ];
    for (method, path, body) in forwarded {
        let (status, reply) =
            send_bounded(follower.clone(), method, path, &admin_key, body, &[]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{method} {path}: {reply}");
    }
    let seen = seen.lock().await.clone();
    assert_eq!(
        seen.iter()
            .map(|(path, ..)| path.as_str())
            .collect::<Vec<_>>(),
        ["/v1/apply", "/v1/batch", "/v1/batch/1", "/v1/upgrade/abort"]
    );
    assert!(
        seen.iter().all(|(_, _, marked, _)| *marked),
        "every forwarded request carries {LEADER_FORWARDED_HEADER}: {seen:?}"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #2701: a follower forwards a secret key rotation and its finalise to
/// the leader, for the cluster key and a namespace's, instead of answering
/// 500 "not the leader". The namespace check is the leader's too: this
/// follower's replica has no namespace key, and it doesn't refuse on that.
#[tokio::test]
async fn a_follower_forwards_secret_rotation_to_the_leader() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (follower, seen, nodes) = follower_of_a_recording_leader(admin).await;

    let bodies = [
        "",
        r#"{"finalize":true}"#,
        r#"{"namespace":"payments"}"#,
        r#"{"namespace":"payments","finalize":true}"#,
    ];
    for body in bodies {
        let (status, reply) = send_bounded(
            follower.clone(),
            "POST",
            "/v1/secret/rotate",
            &admin_key,
            body,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}: {reply}");
    }
    let seen = seen.lock().await.clone();
    assert_eq!(seen.len(), bodies.len(), "{seen:?}");
    for ((path, bearer, marked, forwarded), body) in seen.iter().zip(bodies) {
        assert_eq!(path, "/v1/secret/rotate");
        assert_eq!(
            bearer.as_deref(),
            Some(format!("Bearer {admin_key}").as_str())
        );
        assert!(*marked, "a forwarded rotation carries the forwarded mark");
        assert_eq!(forwarded, body);
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// Send `request` to `app` and read the whole answer, waiting up to
/// `within`. Paused-clock tests pass more than the forward timeout.
async fn send_within(
    app: Router,
    request: axum::http::Request<Body>,
    within: std::time::Duration,
) -> (StatusCode, String) {
    let what = format!("{} {}", request.method(), request.uri());
    let response = tokio::time::timeout(within, async {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).to_string())
    })
    .await;
    response.unwrap_or_else(|_| panic!("{what} didn't answer in {within:?}"))
}

/// A leader that accepts the connection and never answers (a stalled
/// process, or a path that drops its replies) used to hold every request a
/// follower forwarded to it for as long as the TCP connection lived. Each
/// forward now gives up at the forward timeout and answers 504.
#[tokio::test(start_paused = true)]
async fn a_follower_answers_504_when_the_leader_never_answers() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    // Bound, never accepted: the kernel completes the handshake and holds
    // the request, and no answer ever comes back.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = silent.local_addr().unwrap().port();
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, leader_port).await;

    let forwarded = [
        // `forward_to_leader`'s plain answer, and its streamed job apply.
        (
            "POST",
            "/v1/batch",
            r#"{"jobs":[{"name":"render","namespace":"default","spec":{"image":"x:1","command":["true"]}}]}"#,
        ),
        (
            "POST",
            "/v1/apply",
            "[job.render]\nimage = \"x:1\"\ncommand = [\"true\"]\n",
        ),
        // `forward_get_to_leader`.
        ("GET", "/v1/batch/1", ""),
        // An app change's own forward.
        ("POST", "/v1/stop/web/default", ""),
    ];
    for (method, path, body) in forwarded {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {admin_key}"));
        if path != "/v1/apply" && !body.is_empty() {
            request = request.header("content-type", "application/json");
        }
        let started = tokio::time::Instant::now();
        let (status, reply) = send_within(
            follower.clone(),
            request.body(Body::from(body)).unwrap(),
            crate::bun::batch::LEADER_FORWARD_TIMEOUT * 3,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::GATEWAY_TIMEOUT,
            "{method} {path}: {reply}"
        );
        assert!(
            reply.contains("outcome is unknown"),
            "{method} {path}: {reply}"
        );
        assert!(started.elapsed() >= crate::bun::batch::LEADER_FORWARD_TIMEOUT);
    }
    drop(silent);
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// The forward timeout bounds only the wait for a job apply's headers: the
/// leader's event stream then runs until the deployment settles, which can
/// be far longer, and the follower relays every event of it.
#[tokio::test(start_paused = true)]
async fn a_forwarded_job_apply_streams_past_the_forward_timeout() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = listener.local_addr().unwrap().port();
    let leader = axum::Router::new().fallback(|| async {
        let events = futures_util::stream::unfold(0, |sent| async move {
            match sent {
                0 => Some((Ok::<_, std::convert::Infallible>("data: accepted\n\n"), 1)),
                1 => {
                    tokio::time::sleep(crate::bun::batch::LEADER_FORWARD_TIMEOUT * 2).await;
                    Some((Ok("data: complete\n\n"), 2))
                }
                _ => None,
            }
        });
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(events),
        )
    });
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, leader_port).await;

    let request = axum::http::Request::post("/v1/apply")
        .header("authorization", format!("Bearer {admin_key}"))
        .body(Body::from(
            "[job.render]\nimage = \"x:1\"\ncommand = [\"true\"]\n",
        ))
        .unwrap();
    let (status, reply) = send_within(
        follower,
        request,
        crate::bun::batch::LEADER_FORWARD_TIMEOUT * 4,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply, "data: accepted\n\ndata: complete\n\n");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// Before its event stream starts, the leader binds each of a job apply's
/// images against its upstream registry, up to 20 s apiece, and then writes
/// to the council. With three slow registries that runs past the plain
/// forward timeout, so the follower waits for the headers in proportion to
/// the images instead of answering 504 while the leader goes on to commit.
#[tokio::test(start_paused = true)]
async fn a_forwarded_job_apply_waits_for_the_leader_to_bind_each_image() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = listener.local_addr().unwrap().port();
    // Three upstream binds that each run to their limit, then the write.
    let binding =
        3 * crate::pickle::binding::UPSTREAM_BIND_TIMEOUT + crate::council::node::WRITE_TIMEOUT;
    let leader = axum::Router::new().fallback(move || async move {
        tokio::time::sleep(binding).await;
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            "data: accepted\n\n",
        )
    });
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, leader_port).await;
    assert!(binding > crate::bun::batch::LEADER_FORWARD_TIMEOUT);

    let request = axum::http::Request::post("/v1/apply")
        .header("authorization", format!("Bearer {admin_key}"))
        .body(Body::from(
            "[job.a]\nimage = \"a:1\"\ncommand = [\"true\"]\n\
             [job.b]\nimage = \"b:1\"\ncommand = [\"true\"]\n\
             [job.c]\nimage = \"c:1\"\ncommand = [\"true\"]\n",
        ))
        .unwrap();
    let (status, reply) = send_within(follower, request, binding * 4).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply, "data: accepted\n\n");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn lease_created_through_a_lagging_follower_is_in_its_replica_when_returned() {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};
    let network = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    let mut listeners = Vec::new();
    let mut members = std::collections::BTreeMap::new();
    for id in 1..=3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        members.insert(
            id,
            CouncilNodeInfo {
                addr: std::net::SocketAddr::new(address.ip(), address.port() - 3),
                name: format!("node-{id}"),
            },
        );
        listeners.push(listener);
        let node = Arc::new(
            CouncilNode::new(
                id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(id, network.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        network.register(id, &node).await;
        nodes.push(node);
    }
    nodes[0].initialize(members).await.unwrap();
    let leader_port = listeners[0].local_addr().unwrap().port();
    let (owner, owner_key) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let mut routers = Vec::new();
    let mut stops = Vec::new();
    let mut servers = Vec::new();
    for (node, listener) in nodes.iter().zip(listeners) {
        let (commands, _receiver) = mpsc::channel(4);
        let store = crate::sesame::auth::new_token_store();
        *store.write().await = vec![owner.clone()];
        let router = router_with_upgrade(
            commands,
            None,
            None,
            None,
            None,
            None,
            Some(node.clone()),
            Some(store),
            None,
            None,
            None,
            None,
            None,
            leader_port,
            None,
            None,
            None,
            "default".to_string(),
            None,
            crate::bun::build_runner::BuildSettings::with_timeout(900),
            crate::cluster::ClusterHttp::plaintext(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            lease_static_capabilities(),
            crate::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
            None,
        );
        let stop = CancellationToken::new();
        routers.push(router.clone());
        let cancelled = stop.clone();
        servers.push(tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { cancelled.cancelled().await })
                .await
                .unwrap();
        }));
        stops.push(stop);
    }
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await || nodes[2].current_leader().await != Some(1) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    // Node 3 misses replication until the leader and node 2 have committed
    // the lease without it. It heals on that commit, not on a timer: a
    // fixed 300 ms could pass before the lease was written, or a starved
    // healer outlast the follower's replica wait (#2955).
    network.partition(1, 3).await;
    let healer = {
        let network = network.clone();
        let leader = nodes[0].clone();
        tokio::spawn(async move {
            while leader.desired_state().await.test_leases.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            network.heal().await;
        })
    };
    let (status, body) = post_authenticated(
        routers[2].clone(),
        "/v1/test/leases",
        &owner_key,
        r#"{"ttl_seconds":60}"#,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    // The caller's next request, an apply under this lease, checks node
    // 3's own replica before it forwards.
    assert!(
        nodes[2]
            .desired_state()
            .await
            .test_leases
            .contains_key(&lease.lease_id),
        "node 3 returned a lease its own replica did not hold yet"
    );

    healer.await.unwrap();
    for stop in stops {
        stop.cancel();
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
    for server in servers {
        server.await.unwrap();
    }
}

#[tokio::test]
async fn decommission_requires_unscoped_operator_attestation_and_records_its_principal() {
    let council = seeded_council("decommission").await;
    let (admin, admin_key) = named_user_token("operator", crate::sesame::types::ApiRole::Admin);
    let expected_principal =
        crate::sesame::auth::authenticate(&admin_key, std::slice::from_ref(&admin))
            .unwrap()
            .principal_id;
    let (mut scoped, scoped_key) = named_user_token("scoped", crate::sesame::types::ApiRole::Admin);
    scoped.scope.namespaces = Some(vec!["default".into()]);
    let (deployer, deployer_key) =
        named_user_token("deployer", crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin, scoped, deployer],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    let body = serde_json::json!({"node_id":"worker", "workloads_stopped":true, "reason":"powered off for maintenance"}).to_string();
    let path = "/v1/nodes/decommission";
    for (key, expected) in [
        (&scoped_key, StatusCode::FORBIDDEN),
        (&deployer_key, StatusCode::FORBIDDEN),
        (&"internal".into(), StatusCode::FORBIDDEN),
        (&"unknown".into(), StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(
            post_authenticated(app.clone(), path, key, &body, None)
                .await
                .0,
            expected
        );
    }
    for body in [
        r#"{"node_id":"worker","workloads_stopped":false,"reason":"maintenance"}"#,
        r#"{"node_id":"worker","workloads_stopped":true,"reason":" "}"#,
    ] {
        assert_eq!(
            post_authenticated(app.clone(), path, &admin_key, body, None)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let (status, bytes) = post_authenticated(app.clone(), path, &admin_key, &body, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(record["retired_by"], expected_principal);
    assert_eq!(record["node_id"], "worker");
    let (status, again) = post_authenticated(app.clone(), path, &admin_key, &body, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&again).unwrap(),
        record
    );
    assert_eq!(
        get_authenticated(app, "/v1/placements/worker", "internal")
            .await
            .0,
        StatusCode::GONE
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn credential_free_placements_serve_discovery_but_a_service_token_requires_authentication() {
    let council = seeded_council("endpoint-consumer-development").await;
    for service in [None, Some("internal".to_string())] {
        let protected = service.is_some();
        let (app, shutdown) = setup_with_auth_leases_events_and_council(
            vec![],
            service,
            crate::bun::readiness::ReadinessTracker::new(),
            lease_static_capabilities(),
            None,
            None,
            Some(council.clone()),
        )
        .await;
        let node = if protected {
            "protected-worker"
        } else {
            "development-worker"
        };
        assert_eq!(
            get_status(app, &format!("/v1/placements/{node}"), None).await,
            if protected {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            }
        );
        // Neither poll carries a TLS identity, so neither may owe receipts.
        assert!(
            !council
                .desired_state()
                .await
                .endpoint_consumers
                .contains(node)
        );
        shutdown.cancel();
    }
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn placements_expose_only_the_consumers_original_withdrawal_generations() {
    use crate::council::{CouncilResponse, RaftRequest};
    use crate::onion::catalog::{CatalogBackend, EndpointCatalog};
    use crate::onion::service_id::ServiceId;

    let (council, log) = seeded_council_with_log("withdrawal-instructions").await;
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    // Only TLS-authenticated polls register consumers, so enrol directly.
    for consumer in ["worker", "other-worker"] {
        council
            .write(RaftRequest::RegisterEndpointConsumer {
                node_id: consumer.into(),
            })
            .await
            .unwrap();
        assert_eq!(
            get_authenticated(
                app.clone(),
                &format!("/v1/placements/{consumer}"),
                "internal"
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    let mut catalog = EndpointCatalog::default();
    let mut originals = Vec::new();
    for generation in 1..=3_u64 {
        let previous = catalog.clone();
        catalog = catalog
            .reconcile([(
                ServiceId::new("default", "web"),
                8080,
                vec![CatalogBackend {
                    execution: Some(crate::grill::RuntimeExecution {
                        instance_id: crate::grill::InstanceId("default__web-0".into()),
                        generation: format!("{generation:064x}").try_into().unwrap(),
                    }),
                    node_id: "producer".into(),
                    node_ip: "127.0.0.1".parse().unwrap(),
                    host_port: 18080 + generation as u16,
                    healthy: true,
                }],
            )])
            .unwrap();
        assert!(matches!(
            council
                .write(RaftRequest::PublishEndpoints {
                    expected_generation: generation - 1,
                    changes: Box::new(previous.changes_to(&catalog)),
                })
                .await
                .unwrap(),
            CouncilResponse::Applied { .. }
        ));
        originals.push(serde_json::to_value(&catalog.services["default__web"]).unwrap());
        if generation == 2 {
            council
                .write(RaftRequest::RegisterEndpointConsumer {
                    node_id: "late-worker".into(),
                })
                .await
                .unwrap();
            let (status, bytes) =
                get_authenticated(app.clone(), "/v1/placements/late-worker", "internal").await;
            assert_eq!(status, StatusCode::OK);
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["endpoint_generation"], 2);
            assert_eq!(body["endpoint_withdrawals"], serde_json::json!([]));
        }
    }
    let before = council.desired_state().await;
    let before_index = last_log_index(&log).await;
    // The router's leader loop records the cron minute on its own timer, so
    // judge what was written rather than compare log positions (#1331).
    observe_a_later_minute(&council).await;
    for (consumer, expected) in [
        ("worker", vec![1, 2]),
        ("other-worker", vec![1, 2]),
        ("late-worker", vec![2]),
    ] {
        let (status, bytes) = get_authenticated(
            app.clone(),
            &format!("/v1/placements/{consumer}"),
            "internal",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["endpoint_generation"], 3);
        assert_eq!(
            body["endpoint_catalog"],
            serde_json::to_value(&catalog).unwrap()
        );
        let instructions = body["endpoint_withdrawals"].as_array().unwrap();
        assert_eq!(instructions.len(), expected.len());
        for (instruction, generation) in instructions.iter().zip(expected) {
            assert_eq!(instruction["generation"], generation);
            assert_eq!(
                instruction["services"]["default__web"]["service"],
                originals[generation as usize - 1]
            );
            assert_eq!(instruction["services"]["default__web"]["retire_vip"], false);
            assert!(
                instruction.get("consumers").is_none(),
                "do not expose another consumer's obligations"
            );
        }
        // The receiving worker must retain the same exact instructions when decoding.
        let decoded: crate::cluster::orchestrate::NodeAssignments =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), body);
    }
    let after = council.desired_state().await;
    assert_eq!(
        writes_after(&log, before_index).await,
        Vec::<String>::new(),
        "serving instructions wrote to the council"
    );
    assert_eq!(
        before.endpoint_withdrawals, after.endpoint_withdrawals,
        "serving instructions is not a cleanup acknowledgement"
    );
    assert!(matches!(
        council
            .write(RaftRequest::PublishEndpoints {
                expected_generation: 3,
                changes: Box::new(catalog.changes_to(&EndpointCatalog::default())),
            })
            .await
            .unwrap(),
        CouncilResponse::Applied { .. }
    ));
    let (status, bytes) = get_authenticated(app, "/v1/placements/late-worker", "internal").await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["endpoint_generation"], 4);
    assert_eq!(
        body["endpoint_catalog"],
        serde_json::to_value(EndpointCatalog::default()).unwrap()
    );
    let instructions = body["endpoint_withdrawals"].as_array().unwrap();
    assert_eq!(instructions.len(), 2);
    assert_eq!(instructions[1]["generation"], 3);
    assert_eq!(
        instructions[1]["services"]["default__web"]["service"],
        originals[2]
    );
    assert_eq!(
        instructions[1]["services"]["default__web"]["retire_vip"],
        true
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// A node reports only its own failed rollouts: with a TLS identity, the
/// report must name the node that identity belongs to.
#[tokio::test]
async fn a_rollout_failure_must_name_the_reporting_node() {
    let (council, _log, init) = seeded_council_with_init("rollout-failed-peer").await;
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    let as_node_1 = app.layer(axum::Extension(crate::sesame::renewal::TlsPeerCertificate(
        init.node_certificate.certificate_der.clone().into(),
    )));
    let report = |node: &str| {
        format!(
            r#"{{"app_name":"web","namespace":"default","node":"{node}","fingerprint":"0","reason":"test"}}"#
        )
    };
    assert_eq!(
        post_status(
            as_node_1.clone(),
            "/v1/rollouts/failed",
            "internal",
            &report("node-2")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    // Its own report gets past the identity check; the state machine then
    // refuses it because no app `web` exists.
    assert_eq!(
        post_status(
            as_node_1,
            "/v1/rollouts/failed",
            "internal",
            &report("node-1")
        )
        .await,
        StatusCode::CONFLICT
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn unparseable_peer_identity_is_refused_before_any_route() {
    let council = seeded_council("unparseable-peer").await;
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    // The handshake verifier normally rejects this first; if anything
    // slips past it, the retirement check must not wave it through.
    let app = app.layer(axum::Extension(crate::sesame::renewal::TlsPeerCertificate(
        Vec::from(b"not a certificate".as_slice()).into(),
    )));
    assert_eq!(
        get_status(app, "/v1/health", None).await,
        StatusCode::FORBIDDEN
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// Every entry in `log` past `index`, except the task-array leader loop's
/// cron clock, each named by its log id and payload.
///
/// The router spawns that loop, and while any definition has a schedule it
/// commits `CronObserve` on its first tick and again on each new wall-clock
/// minute, on its own timer (with none it writes nothing, #2587). Nothing
/// orders that entry against a test's requests, so counting entries around
/// a request sees it at random (#1331); this judges what was written.
async fn writes_after(log: &crate::council::log_store::MemLogStore, index: u64) -> Vec<String> {
    use openraft::storage::RaftLogReader;
    log.clone()
        .try_get_log_entries(..)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| {
            entry.log_id.index > index
                && !matches!(
                    &entry.payload,
                    openraft::EntryPayload::Normal(crate::council::RaftRequest::TaskArray(write))
                        if matches!(**write, crate::meat::task_array_store::TaskArrayWrite::CronObserve { .. })
                )
        })
        .map(|entry| match entry.payload {
            openraft::EntryPayload::Normal(request) => format!("{}: {request:?}", entry.log_id),
            other => format!("{}: {other:?}", entry.log_id),
        })
        .collect()
}

/// The index of the newest entry in `log`, or 0 when it holds none.
async fn last_log_index(log: &crate::council::log_store::MemLogStore) -> u64 {
    use openraft::storage::RaftLogReader;
    log.clone()
        .try_get_log_entries(..)
        .await
        .unwrap()
        .last()
        .map_or(0, |entry| entry.log_id.index)
}

/// Commit the cron clock's entry for the minute after the wall clock's, as
/// the leader loop would on reaching it, so a test meets that stray entry
/// on every run rather than once in a few hundred.
async fn observe_a_later_minute(council: &crate::council::CouncilNode) {
    let minute = i64::try_from(crate::meat::batch_ids::epoch_now_secs() / 60).unwrap() + 1;
    let response = council
        .write(crate::council::RaftRequest::TaskArray(Box::new(
            crate::meat::task_array_store::TaskArrayWrite::CronObserve { minute },
        )))
        .await
        .unwrap();
    assert!(
        !matches!(response, crate::council::CouncilResponse::Refused { .. }),
        "the cron observation was refused: {response:?}"
    );
}

#[tokio::test]
async fn placements_serve_plaintext_discovery_without_registering_a_consumer() {
    let (council, log) = seeded_council_with_log("endpoint-consumer").await;
    let (token, user_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![token],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    let path = "/v1/placements/worker";
    assert_eq!(
        get_authenticated(app.clone(), path, &user_key).await.0,
        StatusCode::FORBIDDEN
    );
    assert!(council.desired_state().await.endpoint_consumers.is_empty());
    assert_eq!(
        get_authenticated(app.clone(), path, "internal").await.0,
        StatusCode::OK
    );
    // Receipts need a TLS identity; tests/suite/endpoint_withdrawal.rs covers
    // registration for authenticated consumers.
    assert!(
        council.desired_state().await.endpoint_consumers.is_empty(),
        "a plaintext poll registered an obligation nobody can discharge"
    );
    let invalid_peer =
        app.clone()
            .layer(axum::Extension(crate::sesame::renewal::TlsPeerCertificate(
                Vec::from(b"invalid certificate".as_slice()).into(),
            )));
    assert_eq!(
        get_authenticated(invalid_peer, "/v1/placements/imposter", "internal")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(
        !council
            .desired_state()
            .await
            .endpoint_consumers
            .contains("imposter")
    );
    let applied = last_log_index(&log).await;
    // The router's leader loop records the cron minute on its own timer, so
    // judge what was written rather than count entries (#1331).
    observe_a_later_minute(&council).await;
    assert_eq!(
        get_authenticated(app, path, "internal").await.0,
        StatusCode::OK
    );
    assert_eq!(
        writes_after(&log, applied).await,
        Vec::<String>::new(),
        "an unchanged placement poll must not write another registration"
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn cluster_lease_delete_waits_for_system_retirement_acknowledgements() {
    use crate::council::{CouncilResponse, RaftRequest};
    use crate::meat::{AppId, NodeId, Placement, Resources, SchedulingDecision};
    let council = seeded_council("lease-retirement").await;
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let service = "retirement-service-secret";
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![token],
        Some(service.into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/test/leases",
        &plaintext,
        r#"{"ttl_seconds":60}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    let app_id = AppId::new("web", &lease.namespace);
    let config = crate::config::Config::parse("[app.web]\nimage = \"test:v1\"\n").unwrap();
    let mut spec = config.app["web"].clone();
    spec.namespace = Some(lease.namespace.clone());
    for request in [
        RaftRequest::TestLeaseAppSpec {
            lease_id: lease.lease_id.clone(),
            observed_at_unix_ms: crate::testkit::lease::now_unix_millis(),
            app_id: app_id.clone(),
            spec: Box::new(spec),
        },
        RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: app_id.clone(),
            placements: vec![Placement {
                node_id: NodeId::new("worker"),
                resources: Resources::new(500, 1024, 0),
                ordinal: 0,
            }],
        }),
    ] {
        assert!(!matches!(
            write_admission_fixture(&council, request).await.unwrap(),
            CouncilResponse::Refused { .. }
        ));
    }
    let path = format!("/v1/test/leases/{}", lease.lease_id);
    assert_eq!(
        delete_authenticated(app.clone(), &path, &plaintext).await,
        StatusCode::ACCEPTED
    );
    let (status, body) = get_authenticated(app.clone(), "/v1/placements/worker", service).await;
    assert_eq!(status, StatusCode::OK);
    let assignments: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(assignments["retirements"].as_array().map(Vec::len), Some(1));
    let acknowledgement = serde_json::json!({ "lease_id": lease.lease_id,
            "placement": {"app_id": app_id, "node_id": "worker"} })
    .to_string();
    assert_eq!(
        post_authenticated(
            app.clone(),
            "/v1/test/leases/retired",
            &plaintext,
            &acknowledgement,
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_authenticated(
            app.clone(),
            "/v1/test/leases/retired",
            "unknown",
            &acknowledgement,
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    for _ in 0..2 {
        assert_eq!(
            post_authenticated(
                app.clone(),
                "/v1/test/leases/retired",
                service,
                &acknowledgement,
                None
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        delete_authenticated(app.clone(), &path, &plaintext).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_authenticated(app, &path, &plaintext).await.0,
        StatusCode::NOT_FOUND
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn lease_owns_apply_and_release_confirms_cleanup() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
    )
    .await;
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/test/leases",
        &plaintext,
        r#"{"ttl_seconds":30}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();

    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/apply",
        &plaintext,
        r#"
                [app.probe]
                image = "test:v1"
            "#,
        Some(&lease.lease_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    let (status, body) = get_authenticated(
        app.clone(),
        &format!("/v1/test/leases/{}", lease.lease_id),
        &plaintext,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let owned: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    assert_eq!(owned.resources.len(), 1);
    assert!(
        owned
            .resources
            .contains(&crate::testkit::lease::LeasedResource::App {
                app_id: crate::meat::AppId::new("probe", &lease.namespace),
            })
    );

    assert_eq!(
        delete_authenticated(
            app.clone(),
            &format!("/v1/test/leases/{}", lease.lease_id),
            &plaintext,
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_authenticated(
            app,
            &format!("/v1/test/leases/{}", lease.lease_id),
            &plaintext,
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    shutdown.cancel();
}

#[tokio::test]
async fn capacity_apply_requires_admin_and_server_capacity_grant() {
    let (deployer_token, deployer_plaintext) =
        a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (deployer_app, deployer_shutdown) = setup_with_auth_readiness_and_leases(
        vec![deployer_token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        capacity_static_capabilities(),
        None,
    )
    .await;
    let (_, body) = post_authenticated(
        deployer_app.clone(),
        "/v1/test/leases",
        &deployer_plaintext,
        r#"{"ttl_seconds":30}"#,
        None,
    )
    .await;
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    let (status, _) = post_capacity_apply(
        deployer_app,
        &deployer_plaintext,
        &lease.lease_id,
        &lease.namespace,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    deployer_shutdown.cancel();

    let (ungranted_token, ungranted_plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (ungranted_app, ungranted_shutdown) = setup_with_auth_readiness_and_leases(
        vec![ungranted_token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
    )
    .await;
    let (_, body) = post_authenticated(
        ungranted_app.clone(),
        "/v1/test/leases",
        &ungranted_plaintext,
        r#"{"ttl_seconds":30}"#,
        None,
    )
    .await;
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    let (status, _) = post_capacity_apply(
        ungranted_app,
        &ungranted_plaintext,
        &lease.lease_id,
        &lease.namespace,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    ungranted_shutdown.cancel();

    let (admin_token, admin_plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (admin_app, admin_shutdown) = setup_with_auth_readiness_and_leases(
        vec![admin_token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        capacity_static_capabilities(),
        None,
    )
    .await;
    let (_, body) = post_authenticated(
        admin_app.clone(),
        "/v1/test/leases",
        &admin_plaintext,
        r#"{"ttl_seconds":30}"#,
        None,
    )
    .await;
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    let (status, body) = post_capacity_apply(
        admin_app,
        &admin_plaintext,
        &lease.lease_id,
        &lease.namespace,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(String::from_utf8_lossy(&body).contains("live cluster scheduler"));
    admin_shutdown.cancel();
}

#[tokio::test]
async fn lease_ttl_is_server_bounded() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
    )
    .await;
    assert_eq!(
        post_authenticated(
            app.clone(),
            "/v1/test/leases",
            &plaintext,
            r#"{"ttl_seconds":0}"#,
            None,
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_authenticated(
            app,
            "/v1/test/leases",
            &plaintext,
            r#"{"ttl_seconds":61}"#,
            None,
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    shutdown.cancel();
}

#[tokio::test]
async fn lease_mutations_require_the_exact_credential_and_renew_active_records() {
    let (owner_token, owner_plaintext) =
        named_user_token("owner", crate::sesame::types::ApiRole::Deployer);
    let (other_token, other_plaintext) =
        named_user_token("owner", crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![owner_token, other_token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
    )
    .await;
    let (_, body) = post_authenticated(
        app.clone(),
        "/v1/test/leases",
        &owner_plaintext,
        r#"{"ttl_seconds":30}"#,
        None,
    )
    .await;
    let lease: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    let renew_path = format!("/v1/test/leases/{}/renew", lease.lease_id);
    assert_eq!(
        post_authenticated(
            app.clone(),
            &renew_path,
            &other_plaintext,
            r#"{"ttl_seconds":40}"#,
            None,
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, body) = post_authenticated(
        app.clone(),
        &renew_path,
        &owner_plaintext,
        r#"{"ttl_seconds":40}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let renewed: crate::testkit::lease::TestLease = serde_json::from_slice(&body).unwrap();
    assert!(renewed.expires_at_unix_ms > lease.expires_at_unix_ms);
    assert_eq!(
        delete_authenticated(
            app,
            &format!("/v1/test/leases/{}", lease.lease_id),
            &other_plaintext,
        )
        .await,
        StatusCode::FORBIDDEN
    );
    shutdown.cancel();
}

#[tokio::test]
async fn reserved_test_namespace_cannot_bypass_a_lease() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
    )
    .await;
    let (job_status, _) = post_authenticated(
        app.clone(),
        "/v1/apply",
        &plaintext,
        "[job.probe]\nimage = \"test:v1\"\nnamespace = \"rbtest-unleased\"\n",
        None,
    )
    .await;
    assert_eq!(
        job_status,
        StatusCode::CONFLICT,
        "unleased test jobs must not reach the agent"
    );
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/apply",
        &plaintext,
        r#"
                [app.probe]
                image = "test:v1"
                namespace = "rbtest-unleased"
            "#,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (status, body) = post_authenticated(
        app,
        "/v1/apply",
        &plaintext,
        r#"
                [namespace.rbtest-unleased]
                max_apps = 1
            "#,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    shutdown.cancel();
}

#[tokio::test]
async fn public_routes_need_no_token() {
    // Even with enforcement on (a user token exists), health stays open.
    let (token, _pt) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    assert_eq!(get_status(app, "/v1/health", None).await, StatusCode::OK);
    shutdown.cancel();
}

#[tokio::test]
async fn readiness_and_capability_evidence_require_a_token() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    assert_eq!(
        get_status(app.clone(), "/v1/readiness", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_status(app.clone(), "/v1/capabilities", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_status(app.clone(), "/v1/capabilities/cluster", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_status(app.clone(), "/v1/readiness", Some(&plaintext)).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        get_status(app, "/v1/capabilities", Some(&plaintext)).await,
        StatusCode::OK
    );
    shutdown.cancel();
}

#[tokio::test]
async fn readiness_returns_ok_only_after_every_critical_owner_is_ready() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let readiness = crate::bun::readiness::ReadinessTracker::new();
    readiness.register("agent", true).await;
    readiness.register("registry", true).await;
    readiness.ready("agent").await;
    let (app, shutdown) = setup_with_auth_and_readiness(vec![token], None, readiness.clone()).await;
    assert_eq!(
        get_status(app.clone(), "/v1/readiness", Some(&plaintext)).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    readiness.ready("registry").await;
    assert_eq!(
        get_status(app, "/v1/readiness", Some(&plaintext)).await,
        StatusCode::OK
    );
    shutdown.cancel();
}

#[tokio::test]
async fn service_token_authenticates_as_system() {
    let (token, _pt) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) = setup_with_auth(vec![token], Some("rbrg_service".to_string())).await;
    assert_eq!(
        get_status(app, "/v1/status", Some("rbrg_service")).await,
        StatusCode::OK
    );
    shutdown.cancel();
}

/// POST `uri` with a Bearer token; return the status.
async fn post_status(app: Router, uri: &str, bearer: &str, body: &str) -> StatusCode {
    app.oneshot(
        axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap()
    .status()
}

/// Build a router with a seeded council AND a user token of the given role
/// in the store, so role authorisation can be exercised end-to-end.
async fn setup_with_role(
    tag: &str,
    role: crate::sesame::types::ApiRole,
) -> (Router, CancellationToken, String) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let council = seeded_council(tag).await;
    let (token, plaintext) = a_user_token(role);
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(token);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    (app, shutdown, plaintext)
}

#[tokio::test]
async fn admin_token_may_create_tokens() {
    let (app, shutdown, tok) =
        setup_with_role("role-admin", crate::sesame::types::ApiRole::Admin).await;
    let status = post_status(
        app,
        "/v1/token/create",
        &tok,
        &serde_json::json!({ "name": "x", "role": "deployer" }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    shutdown.cancel();
}

/// #2108: a standalone node has no council to export from, and the refusal
/// says what to carry to the new cluster instead.
#[tokio::test]
async fn a_standalone_node_refuses_a_cluster_export_and_says_what_to_do() {
    let (token, tok) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/cluster/export")
                .header("authorization", format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let error = json["error"].as_str().unwrap();
    assert!(error.contains("this node is standalone"), "{error}");
    assert!(error.contains("apply the files you applied"), "{error}");
    shutdown.cancel();
}

#[tokio::test]
async fn admin_token_may_create_a_join_token() {
    let (app, shutdown, tok) =
        setup_with_role("role-admin-join", crate::sesame::types::ApiRole::Admin).await;
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/join-token/create")
                .header("authorization", format!("Bearer {tok}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"ttl_seconds":900,"node_id":"node-02"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["token"]
            .as_str()
            .is_some_and(|token| token.starts_with("rbrg_join_1_"))
    );
    assert_eq!(json["ttl_seconds"], 900);
    shutdown.cancel();
}

#[tokio::test]
async fn join_token_requires_a_node_id() {
    // M4: a token must be bound to a node id. A request without one is a 400,
    // not a token that could enrol anyone.
    let (app, shutdown, tok) =
        setup_with_role("role-admin-join-noid", crate::sesame::types::ApiRole::Admin).await;
    let status = post_status(app, "/v1/join-token/create", &tok, r#"{"ttl_seconds":900}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    shutdown.cancel();
}

#[tokio::test]
async fn non_admin_token_cannot_create_a_join_token() {
    let (app, shutdown, tok) = setup_with_role(
        "role-deployer-join",
        crate::sesame::types::ApiRole::Deployer,
    )
    .await;
    let status = post_status(app, "/v1/join-token/create", &tok, r#"{"ttl_seconds":900}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn service_principal_cannot_create_a_join_token() {
    let (user, _plaintext) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) =
        setup_with_auth(vec![user], Some("rbrg_service_join_test".to_string())).await;
    let status = post_status(
        app,
        "/v1/join-token/create",
        "rbrg_service_join_test",
        r#"{"ttl_seconds":900}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn join_token_ttl_is_bounded() {
    for (tag, ttl) in [("zero", 0), ("too-long", 3_601)] {
        let (app, shutdown, tok) = setup_with_role(
            &format!("join-ttl-{tag}"),
            crate::sesame::types::ApiRole::Admin,
        )
        .await;
        let status = post_status(
            app,
            "/v1/join-token/create",
            &tok,
            &serde_json::json!({ "ttl_seconds": ttl, "node_id": "node-02" }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "ttl={ttl}");
        shutdown.cancel();
    }
}

#[tokio::test]
async fn secret_rotate_rejects_a_malformed_body() {
    // PKI8: a garbage body must not silently default to a (non-finalise)
    // rotation and mutate cluster key state on a typo. The admin passes the
    // role guard, so a 400 here is the parse gate, not authorisation.
    let (app, shutdown, tok) =
        setup_with_role("rotate-malformed", crate::sesame::types::ApiRole::Admin).await;
    let status = post_status(app, "/v1/secret/rotate", &tok, "not json at all").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    shutdown.cancel();
}

#[tokio::test]
async fn secret_rotate_accepts_an_empty_body_as_a_rotation() {
    // The convenience default: no body means "rotate" (not finalise). It
    // must reach the council, so it is anything but a 400.
    let (app, shutdown, tok) =
        setup_with_role("rotate-empty", crate::sesame::types::ApiRole::Admin).await;
    let status = post_status(app, "/v1/secret/rotate", &tok, "").await;
    assert_ne!(status, StatusCode::BAD_REQUEST);
    shutdown.cancel();
}

/// Like `seeded_council`, but the node holds the cluster's wrapping IKM
/// so the rotate endpoint can mint real keypairs.
async fn seeded_council_with_ikm(tag: &str) -> Arc<crate::council::CouncilNode> {
    use std::collections::BTreeMap;

    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};

    let dir = tempfile::Builder::new()
        .prefix(&format!("rb-api-seeded-{tag}-"))
        .tempdir()
        .unwrap();
    let init = crate::sesame::init::initialize_cluster("apitest", "node-1").unwrap();
    drop(dir);

    let raft_router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, raft_router.clone());
    let node = crate::council::CouncilNode::new(
        1,
        CouncilConfig::default(),
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        Some(init.master_secret),
    )
    .await
    .unwrap();
    raft_router.register(1, &node).await;
    let mut members = BTreeMap::new();
    members.insert(
        1,
        CouncilNodeInfo {
            addr: "127.0.0.1:9444".parse().unwrap(),
            name: "node-1".into(),
        },
    );
    node.initialize(members).await.unwrap();

    // Retry while leadership settles after initialize: milliseconds, but
    // the bound only catches a council that never elects (#2955).
    let deadline = tokio::time::Instant::now() + crate::council::ELECTION_HANG_GUARD;
    loop {
        let req = RaftRequest::SecurityStateInit(Box::new(init.security_state.clone()));
        if node.write(req).await.is_ok() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("seeding SecurityState timed out");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Arc::new(node)
}

/// Build an admin-authorised router around an existing council.
async fn router_for_council(
    council: Arc<crate::council::CouncilNode>,
) -> (Router, CancellationToken, String) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(token);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    (app, shutdown, plaintext)
}

#[tokio::test]
async fn secret_public_key_exposes_only_current_public_material_to_scoped_readers() {
    let council = seeded_council_with_ikm("public-key").await;
    let reader = crate::sesame::token::create_token(
        "public-key-reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: Some(vec!["web".into()]),
            namespaces: Some(vec!["team-a".into()]),
        },
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(reader.token);
    let (tx, _rx) = mpsc::channel(1);
    let app = router(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
        Some(store),
        None,
        None,
        None,
        None,
        0,
        None,
    );
    assert_eq!(
        get_status(app.clone(), "/v1/secret/public-key", None).await,
        StatusCode::UNAUTHORIZED
    );
    for generation in 0..=1 {
        if generation == 1 {
            let (key, _) = crate::sesame::secret::generate_age_keypair(
                crate::sesame::types::AgeKeyScope::ClusterWide,
                council.wrapping_ikm().unwrap(),
                generation,
            )
            .unwrap();
            council
                .write(crate::council::RaftRequest::RotateSecretKey {
                    scope: crate::sesame::types::AgeKeyScope::ClusterWide,
                    new_keypair: key,
                    resealed: Vec::new(),
                })
                .await
                .unwrap();
        }
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/secret/public-key")
                    .header("authorization", format!("Bearer {}", reader.plaintext))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json.as_object().unwrap().len(),
            2,
            "public key responses must not serialise the stored keypair"
        );
        assert_eq!(json["generation"], generation);
        let security = council.security_state().await;
        let keypair = security.cluster_age_keypair().unwrap();
        assert_eq!(json["public_key"], keypair.public_key);
        let encrypted =
            crate::sesame::secret::encrypt_secret("probe", json["public_key"].as_str().unwrap())
                .unwrap();
        let identity =
            crate::sesame::secret::unwrap_age_identity(keypair, council.wrapping_ikm().unwrap())
                .unwrap();
        assert_eq!(
            crate::sesame::secret::decrypt_secret(&encrypted, &identity).unwrap(),
            "probe"
        );
    }
}

#[tokio::test]
async fn secret_public_key_refuses_when_cluster_keys_are_unavailable() {
    let (app, shutdown) = setup_with_auth(vec![], None).await;
    assert_eq!(
        get_status(app, "/v1/secret/public-key", None).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    shutdown.cancel();
}

/// PKI8 end-to-end: finalising while a stored secret is still sealed
/// under the retiring generation comes back as a 409 naming the secret.
#[tokio::test]
async fn secret_rotate_finalize_refusal_surfaces_as_conflict() {
    let council = seeded_council_with_ikm("rotate-verify").await;

    // A deployed app with an encrypted secret, sealed under gen 0…
    let spec: crate::config::app::AppSpec = toml::from_str(
        r#"
            image = "t:v1"
            [env]
            DB_PASSWORD = "ENC[AGE:c2VhbGVk]"
            "#,
    )
    .unwrap();
    council
        .write(crate::council::RaftRequest::AppSpec {
            app_id: crate::meat::types::AppId::new("web", "default"),
            spec: Box::new(spec),
        })
        .await
        .unwrap();

    let (app, shutdown, tok) = router_for_council(council).await;

    // …a rotation starts (gen 1)…
    let status = post_status(app.clone(), "/v1/secret/rotate", &tok, "{}").await;
    assert_eq!(status, StatusCode::OK, "starting the rotation succeeds");

    // …and an early finalize is refused with the offender named.
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/secret/rotate")
                .header("authorization", format!("Bearer {tok}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"finalize": true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("default/web/DB_PASSWORD"),
        "the refusal names the stale secret: {json}"
    );
    shutdown.cancel();
}

/// PKI8 end-to-end: a second rotation while one is un-finalised is a 409.
#[tokio::test]
async fn secret_rotate_second_rotation_surfaces_as_conflict() {
    let council = seeded_council_with_ikm("rotate-concurrent").await;
    let (app, shutdown, tok) = router_for_council(council).await;

    let status = post_status(app.clone(), "/v1/secret/rotate", &tok, "{}").await;
    assert_eq!(status, StatusCode::OK);
    let status = post_status(app, "/v1/secret/rotate", &tok, "{}").await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a rotation is already in flight"
    );
    shutdown.cancel();
}

/// Give `namespace` its first key directly, as the leader's opt-in loop
/// would, and return it.
async fn give_namespace_a_key(
    council: &crate::council::CouncilNode,
    namespace: &str,
) -> crate::sesame::types::AgeKeypair {
    let scope = crate::sesame::types::AgeKeyScope::Namespace(namespace.to_string());
    let (key, _) = crate::sesame::secret::generate_age_keypair(
        scope.clone(),
        council.wrapping_ikm().unwrap(),
        0,
    )
    .unwrap();
    council
        .write(crate::council::RaftRequest::RotateSecretKey {
            scope,
            new_keypair: key.clone(),
            resealed: Vec::new(),
        })
        .await
        .unwrap();
    key
}

/// F05 I4: `?namespace=` names a namespace's own public key, a namespace
/// without one is a 404 that says what to do, and a token scoped to other
/// namespaces can't ask.
#[tokio::test]
async fn secret_public_key_serves_a_namespaces_own_key() {
    let council = seeded_council_with_ikm("public-key-namespace").await;
    let team_a = give_namespace_a_key(&council, "team-a").await;
    let (admin, admin_secret) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let team_b_reader = crate::sesame::token::create_token(
        "team-b-reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-b".into()]),
        },
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![admin, team_b_reader.token];
    let (tx, _rx) = mpsc::channel(1);
    let app = router(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
        Some(store),
        None,
        None,
        None,
        None,
        0,
        None,
    );
    let ask = |uri: &'static str, token: String| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };

    let (status, body) = ask(
        "/v1/secret/public-key?namespace=team-a",
        admin_secret.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["public_key"], team_a.public_key);
    assert_eq!(json["generation"], 0);
    let cluster = council.security_state().await;
    assert_ne!(
        json["public_key"],
        cluster.cluster_age_keypair().unwrap().public_key
    );

    let (status, body) = ask(
        "/v1/secret/public-key?namespace=team-b",
        admin_secret.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("secret_key = true"), "{body}");

    let (status, _) = ask(
        "/v1/secret/public-key?namespace=team-a",
        team_b_reader.plaintext.clone(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "team-b's token asks about team-a"
    );
    let (status, _) = ask("/v1/secret/public-key", team_b_reader.plaintext).await;
    assert_eq!(status, StatusCode::OK, "the cluster key is still public");
}

/// #3389: the leader creates an opted-in namespace's key a few seconds
/// after the namespace commits. Asked in between, the answer is a 503 that
/// says to retry, not the 404 for a namespace that never asked for a key.
#[tokio::test]
async fn a_namespace_key_not_created_yet_is_a_retryable_503() {
    let council = seeded_council_with_ikm("public-key-not-ready").await;
    council
        .write(crate::council::RaftRequest::NamespaceSpec {
            name: "shop".to_string(),
            spec: Box::new(crate::config::NamespaceSpec {
                cpu: None,
                memory: None,
                gpu: None,
                max_apps: None,
                max_replicas: None,
                secret_key: true,
            }),
        })
        .await
        .unwrap();
    let (tx, _rx) = mpsc::channel(1);
    let app = router(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
        None,
        None,
        None,
        None,
        None,
        0,
        None,
    );
    let (status, body) = get(app.clone(), "/v1/secret/public-key?namespace=shop").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["code"],
        crate::sesame::types::SECRET_KEY_NOT_READY,
        "{json}"
    );
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("isn't ready yet; retry"),
        "{json}"
    );

    let shop = give_namespace_a_key(&council, "shop").await;
    let (status, body) = get(app, "/v1/secret/public-key?namespace=shop").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["public_key"], shop.public_key);
}

/// F05 I4: a namespace's key rotates and finalises on its own, without
/// touching the cluster key or another namespace's, and both steps are
/// audited with the namespace named.
#[tokio::test]
async fn namespace_rotation_and_finalise_are_per_namespace_and_audited() {
    let (admin, plaintext) = named_user_token("root-op", crate::sesame::types::ApiRole::Admin);
    let council = seeded_council_with_ikm("rotate-namespace").await;
    give_namespace_a_key(&council, "team-a").await;
    give_namespace_a_key(&council, "team-b").await;
    let token_store = crate::sesame::auth::new_token_store();
    *token_store.write().await = vec![admin];
    let events = Arc::new(RwLock::new(crate::bun::events::EventStore::new()));
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&council)),
        Some(token_store),
        None,
        None,
        None,
        None,
        9117,
        Some(Arc::clone(&events)),
    );

    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/secret/rotate",
        &plaintext,
        r#"{"namespace":"team-a"}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let generations = |security: &crate::sesame::types::SecurityState| {
        let mut keys: Vec<(String, u64, bool)> = security
            .age_keypairs
            .iter()
            .map(|kp| {
                let scope = match &kp.scope {
                    crate::sesame::types::AgeKeyScope::ClusterWide => "cluster".to_string(),
                    crate::sesame::types::AgeKeyScope::Namespace(ns) => ns.clone(),
                };
                (scope, kp.generation, kp.read_only)
            })
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(
        generations(&*council.security_state().await),
        [
            ("cluster".to_string(), 0, false),
            ("team-a".to_string(), 0, true),
            ("team-a".to_string(), 1, false),
            ("team-b".to_string(), 0, false),
        ]
    );

    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/secret/rotate",
        &plaintext,
        r#"{"namespace":"team-a","finalize":true}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        generations(&*council.security_state().await),
        [
            ("cluster".to_string(), 0, false),
            ("team-a".to_string(), 1, false),
            ("team-b".to_string(), 0, false),
        ]
    );

    let recorded = events.read().await.recent(20, None, None);
    let audited: Vec<(Option<&str>, Option<&str>, Option<&str>)> = recorded
        .iter()
        .map(|event| {
            (
                event.action.as_deref(),
                event.details.get("scope").map(String::as_str),
                event.details.get("namespace").map(String::as_str),
            )
        })
        .collect();
    assert_eq!(
        audited,
        [
            (Some("secret.rotated"), Some("namespace"), Some("team-a")),
            (
                Some("secret.rotation_finalised"),
                Some("namespace"),
                Some("team-a")
            ),
        ]
    );
    assert!(
        recorded
            .iter()
            .all(|event| event.details.get("token_name").map(String::as_str) == Some("root-op"))
    );
}

/// F05 I4, decision 4: only an Admin scoped to the whole cluster rotates a
/// namespace's key. An Admin scoped to that very namespace can't, and a
/// namespace without a key can't be rotated into having one.
#[tokio::test]
async fn only_an_unscoped_admin_rotates_a_namespace_key() {
    let council = seeded_council_with_ikm("rotate-namespace-who").await;
    give_namespace_a_key(&council, "team-a").await;
    let (admin, admin_secret) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let mut tokens = vec![admin];
    let mut refused = Vec::new();
    for (name, role) in [
        ("team-a-admin", crate::sesame::types::ApiRole::Admin),
        ("team-a-deployer", crate::sesame::types::ApiRole::Deployer),
    ] {
        let scoped = crate::sesame::token::create_token(
            name,
            role,
            crate::sesame::types::TokenScope {
                apps: None,
                namespaces: Some(vec!["team-a".into()]),
            },
            None,
        )
        .unwrap();
        tokens.push(scoped.token);
        refused.push(scoped.plaintext);
    }
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    let (tx, _rx) = mpsc::channel(1);
    let app = router(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
        Some(store),
        None,
        None,
        None,
        None,
        0,
        None,
    );
    let body = r#"{"namespace":"team-a"}"#;

    for secret in &refused {
        assert_eq!(
            post_status(app.clone(), "/v1/secret/rotate", secret, body).await,
            StatusCode::FORBIDDEN
        );
    }
    assert!(
        !council
            .security_state()
            .await
            .age_keypairs
            .iter()
            .any(|kp| kp.read_only),
        "a refused rotation changes no key"
    );
    assert_eq!(
        post_status(
            app.clone(),
            "/v1/secret/rotate",
            &admin_secret,
            r#"{"namespace":"team-b"}"#
        )
        .await,
        StatusCode::CONFLICT,
        "team-b never opted in"
    );
    assert!(!council.security_state().await.has_namespace_key("team-b"));
    assert_eq!(
        post_status(
            app.clone(),
            "/v1/secret/rotate",
            &admin_secret,
            r#"{"namespcae":"team-a"}"#
        )
        .await,
        StatusCode::BAD_REQUEST,
        "a misspelt field must not rotate the cluster key instead"
    );
    assert_eq!(
        post_status(app, "/v1/secret/rotate", &admin_secret, body).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn deployer_token_is_forbidden_from_creating_tokens() {
    let (app, shutdown, tok) =
        setup_with_role("role-dep-tok", crate::sesame::types::ApiRole::Deployer).await;
    let status = post_status(
        app,
        "/v1/token/create",
        &tok,
        &serde_json::json!({ "name": "x", "role": "deployer" }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn deploy_cancellation_checks_every_target_scope_and_is_idempotent() {
    let (admin, admin_secret) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let scoped = crate::sesame::token::create_token(
        "cancel-scoped",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".into()]),
        },
        None,
    )
    .unwrap();
    let secret = scoped.plaintext.clone();
    let (app, shutdown) = setup_with_auth(vec![admin, scoped.token], None).await;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/apply")
                .header("authorization", format!("Bearer {admin_secret}"))
                .body(Body::from(
                    "[app.web]\nimage = 'web:v1'\nnamespace = 'team-b'\n",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let operation_id = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|line| serde_json::from_str::<ApplyEvent>(line.trim()).ok())
        .find_map(|event| match event {
            ApplyEvent::Accepted { operation_id } => Some(operation_id),
            _ => None,
        })
        .unwrap();
    let path = format!("/v1/deploys/operations/{operation_id}/cancel");
    assert_eq!(
        post_status(app.clone(), &path, &secret, "").await,
        StatusCode::FORBIDDEN
    );
    for _ in 0..2 {
        assert_eq!(
            post_status(app.clone(), &path, &admin_secret, "").await,
            StatusCode::OK
        );
    }
    shutdown.cancel();
}

#[tokio::test]
async fn deploy_cancellation_requires_deployer_and_reports_unknown_ids() {
    for (role, expected) in [
        (
            crate::sesame::types::ApiRole::ReadOnly,
            StatusCode::FORBIDDEN,
        ),
        (
            crate::sesame::types::ApiRole::Deployer,
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (app, shutdown, token) = setup_with_role("cancel-role", role).await;
        let status = post_status(app, "/v1/deploys/operations/unknown/cancel", &token, "").await;
        assert_eq!(status, expected);
        shutdown.cancel();
    }
}

#[tokio::test]
async fn deployer_token_may_apply() {
    let (app, shutdown, tok) =
        setup_with_role("role-dep-apply", crate::sesame::types::ApiRole::Deployer).await;
    let status = post_status(app, "/v1/apply", &tok, "[app.web]\nimage = \"x:1\"\n").await;
    // Deployer passes the role guard; the apply itself may then fall to
    // dry-run, but it must not be a 403.
    assert_ne!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn readonly_token_is_forbidden_from_applying() {
    let (app, shutdown, tok) =
        setup_with_role("role-ro-apply", crate::sesame::types::ApiRole::ReadOnly).await;
    let status = post_status(app, "/v1/apply", &tok, "[app.web]\nimage = \"x:1\"\n").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// Build a router whose store holds a Deployer token scoped to namespace
/// `ns`, so AUTH1 scope enforcement can be exercised end-to-end.
async fn setup_scoped_to_namespace(ns: &str) -> (Router, CancellationToken, String) {
    setup_scoped_with_role(ns, crate::sesame::types::ApiRole::Deployer).await
}

async fn setup_scoped_with_role(
    ns: &str,
    role: crate::sesame::types::ApiRole,
) -> (Router, CancellationToken, String) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let scope = crate::sesame::types::TokenScope {
        apps: None,
        namespaces: Some(vec![ns.to_string()]),
    };
    let created = crate::sesame::token::create_token("scoped", role, scope, None).unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(created.token);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None, // no council: local path
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    (app, shutdown, created.plaintext)
}

/// #1125: a controller's token is scoped to its namespace, and the event
/// list answers it with that namespace's events only: not another
/// tenant's, and not cluster events that name no namespace.
#[tokio::test]
async fn a_scoped_token_reads_only_its_own_namespaces_events() {
    use crate::bun::events::{EventKind, EventSeverity, EventStore};
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let scope = crate::sesame::types::TokenScope {
        apps: None,
        namespaces: Some(vec!["team-a".to_string()]),
    };
    let created = crate::sesame::token::create_token(
        "controller",
        crate::sesame::types::ApiRole::Deployer,
        scope,
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(created.token);
    let mut events = EventStore::new();
    let mut record = |app: Option<&str>, namespace: Option<&str>, message: &str| {
        events.record(
            1,
            EventKind::Health,
            EventSeverity::Warning,
            app.map(str::to_string),
            namespace.map(str::to_string),
            Some("node-1".into()),
            message.to_string(),
        );
    };
    record(Some("db"), Some("team-a"), "ours");
    record(Some("db"), Some("team-b"), "theirs");
    record(None, Some("team-a"), "our namespace");
    record(None, None, "the cluster's");
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        Some(Arc::new(RwLock::new(events))),
    );
    let response = app
        .oneshot(
            axum::http::Request::get("/v1/events?limit=10")
                .header("Authorization", format!("Bearer {}", created.plaintext))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let view: crate::bun::cluster_view::ClusterEvents = serde_json::from_slice(&body).unwrap();
    let messages: Vec<&str> = view
        .events
        .iter()
        .map(|event| event.message.as_str())
        .collect();
    assert_eq!(messages, vec!["ours", "our namespace"]);
}

/// Every route that upgrades, rolls back or re-elects the cluster.
const CLUSTER_ADMIN_ROUTES: [&str; 13] = [
    "/v1/os/stage",
    "/v1/os/boot-logs",
    "/v1/os/settings",
    "/v1/os/rollout/start",
    "/v1/os/rollout/resume",
    "/v1/os/rollout/abort",
    "/v1/upgrade/apply",
    "/v1/upgrade/rollback",
    "/v1/upgrade/start",
    "/v1/upgrade/resume",
    "/v1/upgrade/abort",
    "/v1/upgrade/cluster-rollback",
    "/v1/cluster/elect",
];

/// A namespace-scoped Admin clears the role gate, but these routes act on
/// every node and every tenant: it must not start a cluster-wide upgrade.
#[tokio::test]
async fn scoped_admin_is_refused_cluster_wide_upgrades_and_elections() {
    for path in CLUSTER_ADMIN_ROUTES {
        let (app, shutdown, tok) =
            setup_scoped_with_role("team-a", crate::sesame::types::ApiRole::Admin).await;
        let status = post_status(app, path, &tok, "{}").await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "scoped Admin allowed on {path}"
        );
        shutdown.cancel();
    }
}

/// …while an unscoped Admin gets past authorisation (whatever the
/// handler then makes of an empty body).
#[tokio::test]
async fn unscoped_admin_passes_the_cluster_wide_gate() {
    for path in CLUSTER_ADMIN_ROUTES {
        let (app, shutdown, tok) =
            setup_with_role("cluster-admin", crate::sesame::types::ApiRole::Admin).await;
        let status = post_status(app, path, &tok, "{}").await;
        assert!(
            status != StatusCode::FORBIDDEN && status != StatusCode::UNAUTHORIZED,
            "unscoped Admin refused on {path}: {status}"
        );
        shutdown.cancel();
    }
}

/// The status a node answers an upgrade directive with when preparing
/// it fails with `error`, via a stand-in agent.
async fn upgrade_apply_status(error: crate::upgrade::UpgradeError) -> StatusCode {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
    let mut error = Some(error);
    tokio::spawn(async move {
        while let Some(command) = cmd_rx.recv().await {
            if let AgentCommand::UpgradeApply { response, .. } = command
                && let Some(error) = error.take()
            {
                let _ = response.send(Err(crate::bun::BunError::Upgrade(error)));
            }
        }
    });
    let created = crate::sesame::token::create_token(
        "cluster-admin",
        crate::sesame::types::ApiRole::Admin,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(created.token);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    let directive = crate::upgrade::types::UpgradeDirective {
        upgrade_id: "up-1".to_string(),
        target_version: "v0.2.0".parse().unwrap(),
        binary_sha256: "abc".to_string(),
        embedded_signature: String::new(),
        external_signature: None,
        source: crate::upgrade::types::BinarySource::Pickle {
            registry_address: "10.0.0.1:5050".to_string(),
        },
        network_provenance: true,
        allow_downgrade: false,
    };
    post_status(
        app,
        "/v1/upgrade/apply",
        &created.plaintext,
        &serde_json::to_string(&directive).unwrap(),
    )
    .await
}

/// A registry that isn't serving is "not right now": 503, which the
/// orchestrator retries. A blob it doesn't hold, or bytes that don't
/// verify, are a refusal: 409, which pauses the run.
#[tokio::test]
async fn upgrade_apply_answers_503_only_when_the_binary_source_is_unavailable() {
    use crate::upgrade::UpgradeError;
    let unavailable = UpgradeError::FetchUnavailable {
        url: "https://10.0.0.1:5050/v2/reliaburger-bun/blobs/sha256:abc".to_string(),
        reason: "error sending request".to_string(),
    };
    assert_eq!(
        upgrade_apply_status(unavailable).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let missing = UpgradeError::FetchFailed {
        url: "https://10.0.0.1:5050/v2/reliaburger-bun/blobs/sha256:abc".to_string(),
        reason: "status 404 Not Found".to_string(),
    };
    assert_eq!(upgrade_apply_status(missing).await, StatusCode::CONFLICT);
    assert_eq!(
        upgrade_apply_status(UpgradeError::EmbeddedSignatureInvalid).await,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn scoped_deployer_is_refused_stopping_outside_its_namespace() {
    // AUTH1: a Deployer scoped to `a` clears the role gate but is refused
    // on namespace `b`.
    let (app, shutdown, tok) = setup_scoped_to_namespace("a").await;
    let status = post_status(app, "/v1/stop/web/b", &tok, "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn scoped_deployer_is_allowed_stopping_inside_its_namespace() {
    let (app, shutdown, tok) = setup_scoped_to_namespace("a").await;
    // In-scope: it passes authorisation (may 404 on a missing app, but
    // never 403).
    let status = post_status(app, "/v1/stop/web/a", &tok, "").await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn scoped_deployer_is_refused_applying_an_out_of_scope_app() {
    // AUTH1 on apply: the manifest's namespace is out of scope.
    let (app, shutdown, tok) = setup_scoped_to_namespace("a").await;
    let manifest = "[app.web]\nimage = \"x:1\"\nnamespace = \"b\"\n";
    let status = post_status(app, "/v1/apply", &tok, manifest).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

fn deployer_context() -> crate::sesame::auth::AuthContext {
    crate::sesame::auth::AuthContext {
        token_name: "ci".into(),
        principal_id: "ci-credential".into(),
        role: crate::sesame::types::ApiRole::Deployer,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: crate::sesame::types::ApiRole::Deployer,
        scoped_apps: None,
        scoped_namespaces: None,
    }
}

async fn apply_as_context(
    app: &Router,
    auth: crate::sesame::auth::AuthContext,
    manifest: &str,
) -> StatusCode {
    let mut request = axum::http::Request::post("/v1/apply")
        .body(Body::from(manifest.to_owned()))
        .unwrap();
    request.extensions_mut().insert(auth);
    app.clone().oneshot(request).await.unwrap().status()
}

/// Actor commands are visible, but common jobs execute through a fake indexed worker.
/// Real ProcessGrill and runc tests separately qualify runtime effects.
type WorkloadAdmissionTrace = AgentCommand;

async fn workload_admission_fixture(
    tag: &str,
) -> (
    Router,
    Arc<crate::council::CouncilNode>,
    mpsc::Receiver<WorkloadAdmissionTrace>,
) {
    let council = seeded_council(tag).await;
    let (tx, mut incoming) = mpsc::channel(16);
    let (mutations, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        while let Some(command) = incoming.recv().await {
            if mutations.send(command).await.is_err() {
                break;
            }
        }
    });
    // Lasts until the process exits: the leader loop outlives the test's
    // body, and would write the tasks again after a `TempDir` went (#3039).
    let directory = crate::process_scratch::process_scratch_dir();
    let node = crate::bun::task_array_node::TaskArrayNode::new(
        crate::bun::task_array_node::TaskArrayNodeConfig {
            root: directory.join("tasks"),
            policy: crate::config::process_workloads::ProcessWorkloadsConfig {
                mount_isolation: false,
                allowed_binaries: vec!["/bin/sh".into(), "/bin/true".into()],
            },
            default_concurrency: 8,
            backoff: (std::time::Duration::ZERO, std::time::Duration::ZERO),
            group_commit: Default::default(),
            audit_dir: None,
        },
        crate::bun::task_array_node::NodeRunner::Fake(
            crate::bun::task_executor::FakeRunner::always_succeeds(),
        ),
    );
    // The leader loop ticks every 10ms. On the wall clock, an every-minute
    // schedule applied just before a minute boundary would fire mid-test.
    // Holding cron time still at the fixture's start means no occurrence can
    // come due: apply stamps a schedule with the wall-clock minute, which is
    // never earlier than this one (#868).
    let cron_clock =
        crate::bun::task_array_leader::CronClock::manual(crate::meat::batch_ids::epoch_now_secs());
    let service = Arc::new(
        crate::bun::task_array_leader::TaskArrayService::with_timings(
            Some(Arc::new(node)),
            std::time::Duration::from_millis(10),
            std::time::Duration::from_secs(30),
        )
        .with_cron_clock(cron_clock),
    );
    let app = router_with_upgrade(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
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
        "default".into(),
        Some("local".into()),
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
        Some(service),
    );
    (app, council, rx)
}

/// How long applied jobs get to settle through the common executor. On a
/// quiet host it takes well under a second, but the path crosses several
/// Raft writes and the task ledger's commits, and at 12 nextest threads
/// with the host's disk busy it overran a 5 s bound once in ten runs
/// (#2305). The wait ends as soon as every job succeeds, and it fails with
/// its own message before nextest's 60 s kill.
const SETTLEMENT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(45);

async fn assert_authorised_job_dispatch_and_settlement(
    commands: &mut mpsc::Receiver<WorkloadAdmissionTrace>,
    council: &crate::council::CouncilNode,
    expected: &crate::config::Config,
    _rerun: bool,
) {
    tokio::time::timeout(SETTLEMENT_DEADLINE, async {
        loop {
            let desired = council.desired_state().await;
            if expected.job.iter().all(|(name, spec)| {
                let namespace = spec.namespace.as_deref().unwrap_or("default");
                desired.task_arrays.jobs().runs().any(|(id, run)| {
                    run.name == *name
                        && run.namespace == namespace
                        && desired.task_arrays.get(id).is_some_and(|record| {
                            record.state.summary().status
                                == crate::meat::task_array_state::TaskArrayStatus::Succeeded
                                && record.template.image == spec.image
                                && record.template.exec == spec.exec
                                && record.template.script == spec.script
                        })
                })
            }) {
                if desired
                    .task_arrays
                    .deployments()
                    .any(|(_, record)| !record.completed)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    continue;
                }
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("authorised work did not complete through the common executor");
    let desired = council.desired_state().await;
    for (name, spec) in &expected.job {
        let namespace = spec.namespace.as_deref().unwrap_or("default");
        let definition = &desired
            .task_arrays
            .jobs()
            .definition(namespace, name)
            .unwrap()
            .definition;
        assert_eq!(definition.tasks.count, 1);
        assert!(!definition.replay_unknown);
        assert_eq!(definition.template.image, spec.image);
        assert_eq!(definition.template.exec, spec.exec);
        assert_eq!(definition.template.script, spec.script);
    }
    assert!(
        commands.try_recv().is_err(),
        "common jobs dispatched through the supervisor"
    );
}

/// A manifest of one app named `name` in `namespace` with an ingress
/// route on `host` at `path`.
fn ingress_manifest(name: &str, namespace: &str, host: &str, path: &str) -> String {
    format!(
        "[app.{name}]\nimage = \"test:v1\"\nport = 8080\nnamespace = \"{namespace}\"\n\
         [app.{name}.ingress]\nhost = \"{host}\"\npath = \"{path}\"\n"
    )
}

/// Every node routes a host's requests by longest path prefix, then path,
/// then app name, across every app on that host. Nothing checked who
/// already served a host, so a Deployer scoped to `dev` could put an app
/// on `shop`'s host at a longer prefix (or at `/` with a name that sorts
/// first) and take `shop`'s requests. A scoped token may now only put a
/// route on a host whose existing routes all lie inside its scope.
#[tokio::test]
async fn scoped_deployer_cannot_route_a_host_another_namespace_serves() {
    let (app, council, _commands) = workload_admission_fixture("ingress-host-scope").await;
    let shop: crate::config::app::AppSpec = toml::from_str(
        "image = \"test:v1\"\nport = 8080\n[ingress]\nhost = \"shop.example.com\"\npath = \"/\"\n",
    )
    .unwrap();
    council
        .write(crate::council::RaftRequest::AppSpec {
            app_id: crate::meat::types::AppId::new("web", "shop"),
            spec: Box::new(shop),
        })
        .await
        .unwrap();
    let scoped_to = |namespace: &str| {
        let mut auth = deployer_context();
        auth.scoped_namespaces = Some(vec![namespace.to_string()]);
        auth
    };

    for manifest in [
        ingress_manifest("aaa", "dev", "shop.example.com", "/login"),
        ingress_manifest("aaa", "dev", "shop.example.com", "/"),
        ingress_manifest("aaa", "dev", "SHOP.Example.com", "/"),
    ] {
        assert_eq!(
            apply_as_context(&app, scoped_to("dev"), &manifest).await,
            StatusCode::FORBIDDEN,
            "a token scoped to dev took shop's host: {manifest}"
        );
    }
    let desired = council.desired_state().await;
    assert!(
        !desired
            .apps
            .contains_key(&crate::meat::types::AppId::new("aaa", "dev")),
        "the refused app reached the desired state"
    );

    // Its own host, a second route on its own namespace's host, a
    // cluster-wide token sharing the host on purpose, and the original app
    // re-applied on the now-shared host all still apply.
    for (auth, manifest) in [
        (
            scoped_to("dev"),
            ingress_manifest("aaa", "dev", "dev.example.com", "/"),
        ),
        (
            scoped_to("shop"),
            ingress_manifest("api", "shop", "shop.example.com", "/api"),
        ),
        (
            deployer_context(),
            ingress_manifest("help", "support", "shop.example.com", "/help"),
        ),
        // Once shared, each app keeps its route through later applies.
        (
            scoped_to("shop"),
            ingress_manifest("web", "shop", "shop.example.com", "/"),
        ),
    ] {
        assert_ne!(
            apply_as_context(&app, auth, &manifest).await,
            StatusCode::FORBIDDEN,
            "an apply inside the token's scope was refused: {manifest}"
        );
    }
    council.shutdown().await.unwrap();
}

/// A manifest with a job takes the job lifecycle instead of the app path,
/// and its apps take ingress hosts too, so the host rule holds there: an
/// app beside a job can't route a host another namespace serves.
#[tokio::test]
async fn scoped_deployer_cannot_route_another_namespaces_host_beside_a_job() {
    let (app, council, _commands) = workload_admission_fixture("ingress-host-job").await;
    let shop: crate::config::app::AppSpec = toml::from_str(
        "image = \"test:v1\"\nport = 8080\n[ingress]\nhost = \"shop.example.com\"\npath = \"/\"\n",
    )
    .unwrap();
    council
        .write(crate::council::RaftRequest::AppSpec {
            app_id: crate::meat::types::AppId::new("web", "shop"),
            spec: Box::new(shop),
        })
        .await
        .unwrap();
    let mut dev = deployer_context();
    dev.scoped_namespaces = Some(vec!["dev".to_string()]);
    let job = "[job.work]\nimage = \"test:v1\"\nnamespace = \"dev\"\n";

    let taking = format!(
        "{}{job}",
        ingress_manifest("aaa", "dev", "shop.example.com", "/login")
    );
    assert_eq!(
        apply_as_context(&app, dev.clone(), &taking).await,
        StatusCode::FORBIDDEN,
        "an app beside a job took another namespace's host"
    );
    assert!(
        !council
            .desired_state()
            .await
            .apps
            .contains_key(&crate::meat::types::AppId::new("aaa", "dev"))
    );

    let own = format!(
        "{}{job}",
        ingress_manifest("aaa", "dev", "dev.example.com", "/")
    );
    assert_ne!(
        apply_as_context(&app, dev, &own).await,
        StatusCode::FORBIDDEN,
        "an app beside a job was refused its own host"
    );
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn administrative_manifests_require_unscoped_user_admin_before_any_write() {
    let (app, council, mut commands) = workload_admission_fixture("manifest-admin").await;
    let declarations = [
        "[permission.ci]\nactions = [\"deploy\", \"host-exec\"]\napps = [\"*\"]\n",
        "[namespace.default]\nmax_apps = 1000\n",
    ];
    for declaration in declarations {
        for mixed in [false, true] {
            let manifest = if mixed {
                format!(
                    "{declaration}[app.web]\nimage = \"test:v1\"\n[job.work]\nimage = \"test:v1\"\n"
                )
            } else {
                declaration.to_owned()
            };
            for auth in [
                deployer_context(),
                {
                    let mut auth = deployer_context();
                    auth.role = crate::sesame::types::ApiRole::Admin;
                    auth.scoped_namespaces = Some(vec!["default".into()]);
                    auth
                },
                {
                    let mut auth = deployer_context();
                    auth.role = crate::sesame::types::ApiRole::Admin;
                    auth.token_name = crate::sesame::auth::SYSTEM_PRINCIPAL.into();
                    auth
                },
            ] {
                assert_eq!(
                    apply_as_context(&app, auth, &manifest).await,
                    StatusCode::FORBIDDEN
                );
                let desired = council.desired_state().await;
                assert!(desired.permissions.is_empty());
                assert!(desired.namespaces.is_empty());
                assert!(desired.apps.is_empty());
                assert!(matches!(
                    commands.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
            }
        }
    }
    let mut auth = deployer_context();
    auth.role = crate::sesame::types::ApiRole::Admin;
    let mut request = axum::http::Request::post("/v1/apply")
        .body(Body::from(declarations.join("")))
        .unwrap();
    request.extensions_mut().insert(auth);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&body).contains("error"));
    let desired = council.desired_state().await;
    assert!(desired.permissions.contains_key("ci"));
    assert_eq!(desired.namespaces["default"].max_apps, Some(1000));
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_job_rerun_preserves_authority_and_refuses_mixed_manifests() {
    let (app, council, mut commands) = workload_admission_fixture("rerun-admission").await;
    let manifest = "[job.work]\nimage = 'test:v1'\nnamespace = 'team'\n";
    let mut scoped = deployer_context();
    scoped.scoped_namespaces = Some(vec!["other".into()]);
    let mut system = deployer_context();
    system.token_name = crate::sesame::auth::SYSTEM_PRINCIPAL.into();
    for (auth, header, body, expected) in [
        (
            scoped,
            "acknowledged",
            manifest.to_string(),
            StatusCode::FORBIDDEN,
        ),
        (
            system,
            "acknowledged",
            manifest.to_string(),
            StatusCode::FORBIDDEN,
        ),
        (
            deployer_context(),
            "true",
            manifest.to_string(),
            StatusCode::BAD_REQUEST,
        ),
        (
            deployer_context(),
            "acknowledged",
            format!("{manifest}[app.web]\nimage = 'test:v1'\n"),
            StatusCode::BAD_REQUEST,
        ),
        (
            deployer_context(),
            "acknowledged",
            format!("{manifest}schedule = '* * * * *'\n"),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let mut request = axum::http::Request::post("/v1/apply")
            .header("x-reliaburger-rerun-jobs", header)
            .body(Body::from(body))
            .unwrap();
        request.extensions_mut().insert(auth);
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            expected
        );
        assert!(commands.try_recv().is_err());
        assert!(council.desired_state().await.apps.is_empty());
    }
    let mut request = axum::http::Request::post("/v1/apply")
        .header("x-reliaburger-rerun-jobs", "acknowledged")
        .body(Body::from(manifest))
        .unwrap();
    request.extensions_mut().insert(deployer_context());
    assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
    assert_authorised_job_dispatch_and_settlement(
        &mut commands,
        &council,
        &crate::config::Config::parse(manifest).unwrap(),
        true,
    )
    .await;
    assert!(council.desired_state().await.apps.is_empty());
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn job_apply_checks_namespace_and_app_scope_before_enqueuing_work() {
    let (app, council, mut commands) = workload_admission_fixture("job-scope").await;
    for (apps, namespaces) in [
        (None, Some(vec!["allowed".into()])),
        (Some(vec!["allowed".into()]), None),
    ] {
        let mut auth = deployer_context();
        auth.scoped_apps = apps;
        auth.scoped_namespaces = namespaces;
        assert_eq!(
            apply_as_context(
                &app,
                auth,
                "[job.denied]\nimage = \"test:v1\"\nnamespace = \"denied\"\n"
            )
            .await,
            StatusCode::FORBIDDEN
        );
        assert!(matches!(
            commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    let mut auth = deployer_context();
    auth.scoped_apps = Some(vec!["allowed".into()]);
    auth.scoped_namespaces = Some(vec!["allowed".into()]);
    assert_eq!(
        apply_as_context(
            &app,
            auth,
            "[job.allowed]\nimage = \"test:v1\"\nnamespace = \"allowed\"\n"
        )
        .await,
        StatusCode::OK
    );
    assert_authorised_job_dispatch_and_settlement(
        &mut commands,
        &council,
        &crate::config::Config::parse(
            "[job.allowed]\nimage = \"test:v1\"\nnamespace = \"allowed\"\n",
        )
        .unwrap(),
        false,
    )
    .await;
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn workload_manifests_cannot_reference_leased_images_without_ownership() {
    let (app, council, mut commands) = workload_admission_fixture("leased-image-admission").await;
    for fragment in [
        "[app.bad]\nimage = 'rbtest-run1/web:latest'\n",
        "[app.bad]\nimage = 'ordinary:v1'\n[[app.bad.init]]\nimage = 'registry.example:5050/rbtest-run1/web:latest'\n",
        "[job.bad]\nimage = 'rbtest-run1/web:latest'\n",
    ] {
        let manifest = format!("[app.safe]\nimage = 'ordinary:v1'\n{fragment}");
        assert_eq!(
            apply_as_context(&app, deployer_context(), &manifest).await,
            StatusCode::FORBIDDEN
        );
        assert!(council.desired_state().await.apps.is_empty());
        assert!(matches!(
            commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn out_of_scope_job_refuses_the_entire_manifest_before_app_commit() {
    let (app, council, mut commands) = workload_admission_fixture("mixed-job-scope").await;
    let mut auth = deployer_context();
    auth.scoped_namespaces = Some(vec!["allowed".into()]);
    let manifest = "[app.allowed]\nimage = \"test:v1\"\nnamespace = \"allowed\"\n[job.denied]\nimage = \"test:v1\"\nnamespace = \"denied\"\n";
    assert_eq!(
        apply_as_context(&app, auth, manifest).await,
        StatusCode::FORBIDDEN
    );
    assert!(council.desired_state().await.apps.is_empty());
    assert!(matches!(
        commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn workload_apply_checks_deploy_and_host_execution_permission_for_jobs_and_apps() {
    let (app, council, mut commands) = workload_admission_fixture("job-permissions").await;
    for (actions, fragments, expected) in [
        (
            vec!["logs"],
            vec!["image = \"test:v1\""],
            StatusCode::FORBIDDEN,
        ),
        (
            vec!["deploy"],
            vec!["script = \"echo hello\"", "exec = \"/bin/true\""],
            StatusCode::FORBIDDEN,
        ),
        (
            vec!["deploy", "host-exec"],
            vec!["script = \"echo hello\"", "exec = \"/bin/true\""],
            StatusCode::OK,
        ),
    ] {
        council
            .write(crate::council::RaftRequest::PermissionSpec {
                name: "ci".into(),
                spec: Box::new(crate::config::PermissionSpec {
                    actions: actions.into_iter().map(str::to_string).collect(),
                    apps: vec!["*".into()],
                    namespaces: None,
                }),
            })
            .await
            .unwrap();
        for fragment in &fragments {
            // Apps are cluster-scheduled; exercise their refusal paths here.
            // The positive local-job path also proves the grant opens the gate.
            let kinds: &[&str] = if expected == StatusCode::OK {
                &["job"]
            } else {
                &["app", "job"]
            };
            for kind in kinds {
                let runtime = if *kind == "job" && !fragment.starts_with("image") {
                    "runtime = 'process'\n"
                } else {
                    ""
                };
                let manifest = format!("[{kind}.work]\n{runtime}{fragment}\n");
                assert_eq!(
                    apply_as_context(&app, deployer_context(), &manifest).await,
                    expected,
                    "{manifest}"
                );
                if expected == StatusCode::OK {
                    assert_authorised_job_dispatch_and_settlement(
                        &mut commands,
                        &council,
                        &crate::config::Config::parse(&manifest).unwrap(),
                        false,
                    )
                    .await;
                } else {
                    assert!(matches!(
                        commands.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                    assert!(council.desired_state().await.apps.is_empty());
                }
            }
        }
    }
    council.shutdown().await.unwrap();
}

/// Apply `manifest` as the `ci` deployer, whose permission block grants
/// `actions` on every app, and return the status.
async fn apply_under_permission_block(tag: &str, actions: &[&str], manifest: &str) -> StatusCode {
    let (app, council, _commands) = workload_admission_fixture(tag).await;
    council
        .write(crate::council::RaftRequest::PermissionSpec {
            name: "ci".into(),
            spec: Box::new(crate::config::PermissionSpec {
                actions: actions.iter().map(|action| action.to_string()).collect(),
                apps: vec!["*".into()],
                namespaces: None,
            }),
        })
        .await
        .unwrap();
    let status = apply_as_context(&app, deployer_context(), manifest).await;
    if status == StatusCode::FORBIDDEN {
        assert!(council.desired_state().await.apps.is_empty());
    }
    council.shutdown().await.unwrap();
    status
}

const HOST_PATH_VOLUME: &str = "[app.thief]\nimage = \"test:v1\"\n\
    [[app.thief.volumes]]\npath = \"/steal\"\n\
    source = \"/var/lib/reliaburger/volumes/team-b/db\"\n";

const HOST_PATH_CONFIG_FILE: &str = "[app.reader]\nimage = \"test:v1\"\n\
    [[app.reader.config_file]]\npath = \"/etc/shadow-copy\"\nsource = \"/etc/shadow\"\n";

#[tokio::test]
async fn host_path_volume_needs_host_exec_under_a_permission_block() {
    assert_eq!(
        apply_under_permission_block("host-volume-deploy", &["deploy"], HOST_PATH_VOLUME).await,
        StatusCode::FORBIDDEN
    );
    assert_ne!(
        apply_under_permission_block(
            "host-volume-host-exec",
            &["deploy", "host-exec"],
            HOST_PATH_VOLUME
        )
        .await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn host_path_config_file_needs_host_exec_under_a_permission_block() {
    assert_eq!(
        apply_under_permission_block("host-config-deploy", &["deploy"], HOST_PATH_CONFIG_FILE)
            .await,
        StatusCode::FORBIDDEN
    );
    assert_ne!(
        apply_under_permission_block(
            "host-config-host-exec",
            &["deploy", "host-exec"],
            HOST_PATH_CONFIG_FILE
        )
        .await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn managed_volume_needs_only_deploy() {
    let manifest = "[app.db]\nimage = \"test:v1\"\n[[app.db.volumes]]\npath = \"/data\"\n";
    assert_ne!(
        apply_under_permission_block("managed-volume-deploy", &["deploy"], manifest).await,
        StatusCode::FORBIDDEN
    );
}

const RUNTIME_KNOBS: &str = "[app.lb]\nimage = \"test:v1\"\n\
    [app.lb.runtime]\ncapabilities = [\"IPC_OWNER\"]\n";

/// #1122: the token gate on its own. A deployer whose permission block
/// grants `deploy` but not `host-exec` can't apply an app with a runtime
/// knob, and the refusal names the field, the value and the gate. Nothing
/// reaches Raft.
#[tokio::test]
async fn a_runtime_knob_needs_host_exec_and_the_refusal_names_the_token_gate() {
    let (app, council, _commands) = workload_admission_fixture("knob-deploy-only").await;
    council
        .write(crate::council::RaftRequest::PermissionSpec {
            name: "ci".into(),
            spec: Box::new(crate::config::PermissionSpec {
                actions: vec!["deploy".into()],
                apps: vec!["*".into()],
                namespaces: None,
            }),
        })
        .await
        .unwrap();
    let mut request = axum::http::Request::post("/v1/apply")
        .body(Body::from(RUNTIME_KNOBS))
        .unwrap();
    request.extensions_mut().insert(deployer_context());
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let message = String::from_utf8_lossy(&body);
    assert!(
        message.contains("runtime.capabilities CAP_IPC_OWNER"),
        "{message}"
    );
    assert!(message.contains("token gate"), "{message}");
    assert!(message.contains("host-exec"), "{message}");
    assert!(council.desired_state().await.apps.is_empty());
    council.shutdown().await.unwrap();

    assert_ne!(
        apply_under_permission_block("knob-host-exec", &["deploy", "host-exec"], RUNTIME_KNOBS)
            .await,
        StatusCode::FORBIDDEN
    );
}

#[test]
fn apply_notes_each_runtime_knob_needs_a_node_allowlist_entry() {
    let config = crate::config::Config::parse(RUNTIME_KNOBS).unwrap();
    let notes = super::apply::runtime_knob_notes(&config);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("app.lb"), "{notes:?}");
    assert!(
        notes[0].contains("runtime.capabilities CAP_IPC_OWNER"),
        "{notes:?}"
    );
    assert!(notes[0].contains("allowed_capabilities"), "{notes:?}");
}

/// Review of #3268: a standby app with several managed volumes is told
/// its copies aren't one point in time across them.
#[test]
fn apply_notes_a_standby_app_whose_volumes_are_cut_one_after_the_other() {
    let two = crate::config::Config::parse(
        "[app.db]\nimage = \"postgres:17\"\n[[app.db.volumes]]\npath = \"/data\"\n\
         [[app.db.volumes]]\npath = \"/wal\"\n[app.db.standby]\nmax_loss = \"5m\"\n",
    )
    .unwrap();
    let notes = super::apply::standby_notes(&two);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("app.db") && notes[0].contains("WAL"),
        "{notes:?}"
    );
    let one = crate::config::Config::parse(
        "[app.db]\nimage = \"postgres:17\"\n[[app.db.volumes]]\npath = \"/data\"\n\
         [app.db.standby]\nmax_loss = \"5m\"\n",
    )
    .unwrap();
    assert!(super::apply::standby_notes(&one).is_empty());
}

#[test]
fn apply_notes_each_host_path_source_needs_a_node_allowlist_entry() {
    let config = crate::config::Config::parse(HOST_PATH_VOLUME).unwrap();
    let notes = super::apply::host_path_notes(&config);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("app.thief"), "{notes:?}");
    assert!(notes[0].contains("allowed_host_paths"), "{notes:?}");
    let managed = crate::config::Config::parse(
        "[app.db]\nimage = \"test:v1\"\n[[app.db.volumes]]\npath = \"/data\"\n",
    )
    .unwrap();
    assert!(super::apply::host_path_notes(&managed).is_empty());
}

/// A completed history entry for `web` in the `default` namespace; tests
/// override the fields they care about.
fn sample_history_entry(image: &str) -> DeployHistoryEntry {
    use crate::meat::types::AppId;
    DeployHistoryEntry {
        id: crate::meat::deploy_types::DeployId(1),
        app_id: AppId {
            name: "web".to_string(),
            namespace: "default".to_string(),
        },
        image: image.to_string(),
        result: crate::meat::deploy_types::DeployResult::Completed,
        created_at: std::time::SystemTime::UNIX_EPOCH,
        completed_at: std::time::SystemTime::UNIX_EPOCH,
        steps_completed: 1,
        steps_total: 1,
        spec: None,
    }
}

/// Router with a seeded deploy history and no token store, so the
/// namespace filter can be checked without an auth layer in the way.
async fn setup_with_deploy_history(
    history: Arc<RwLock<crate::bun::agent::DeployHistory>>,
) -> (Router, CancellationToken) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let app = router(
        cmd_tx,
        None,
        None,
        Some(history),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    (app, shutdown)
}

/// GET a URI and return the response body as a string.
async fn get_body(app: Router, uri: &str) -> String {
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Router whose `ApiState` reports the given static capabilities, so the
/// endpoint can be driven without a live cluster.
async fn setup_with_capabilities(
    statics: crate::bun::capabilities::StaticCapabilities,
    mayo: bool,
) -> (Router, CancellationToken, tempfile::TempDir) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    // A real store, because the point is that `Some(..)` on `ApiState`
    // is what the endpoint reads — not a flag we could fake.
    let mayo_dir = tempfile::tempdir().unwrap();
    let mayo_store = if mayo {
        Some(Arc::new(RwLock::new(MayoStore::new(
            mayo_dir.path().to_path_buf(),
        ))))
    } else {
        None
    };
    let app = router_with_upgrade(
        cmd_tx,
        mayo_store,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
        None,
        None,
        "default".to_string(),
        None,
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        statics,
        crate::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        None,
    );
    (app, shutdown, mayo_dir)
}

/// The endpoint must read the *live* `ApiState`, not a snapshot taken at
/// construction: a subsystem that was never built shows as `false`, and
/// that is what tells a caller "skipped" rather than "broken".
#[tokio::test]
async fn capabilities_reports_wired_subsystems() {
    let (app, shutdown, _mayo_dir) = setup_with_capabilities(
        crate::bun::capabilities::StaticCapabilities {
            container_runtime: "process".to_string(),
            ..Default::default()
        },
        true,
    )
    .await;
    let body = get_body(app.clone(), "/v1/capabilities").await;
    let capabilities: crate::bun::capabilities::ClusterCapabilities =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));

    assert!(capabilities.metrics, "mayo was wired: {body}");
    assert!(!capabilities.council, "no council was wired: {body}");
    assert!(!capabilities.registry);
    let buildah = crate::bun::build_runner::local_buildah_available().await;
    assert_eq!(capabilities.buildah, Some(buildah));
    assert_eq!(capabilities.container_runtime, "process");
    assert!(!capabilities.version.is_empty());
    assert_eq!(
        capabilities.schema_version,
        crate::bun::capabilities::CAPABILITY_SCHEMA_VERSION
    );
    assert!(capabilities.readiness.is_some());
    assert!(capabilities.placement.is_some());
    assert!(capabilities.expires_at_unix_ms > capabilities.observed_at_unix_ms);

    let body = get_body(app, "/v1/capabilities/cluster").await;
    let cluster: crate::bun::capabilities::ClusterCapabilityReport =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
    assert_eq!(cluster.nodes.len(), 1);
    assert!(matches!(
        cluster.nodes[0],
        crate::bun::capabilities::CollectedNodeCapability::Evidence { .. }
    ));
    shutdown.cancel();
}

#[tokio::test]
async fn capabilities_reports_the_environment_tag() {
    let (app, shutdown, _mayo_dir) = setup_with_capabilities(
        crate::bun::capabilities::StaticCapabilities {
            environment: Some("production".to_string()),
            container_runtime: "runc".to_string(),
            ..Default::default()
        },
        false,
    )
    .await;
    let body = get_body(app, "/v1/capabilities").await;
    let capabilities: crate::bun::capabilities::ClusterCapabilities =
        serde_json::from_str(&body).unwrap();
    assert_eq!(capabilities.environment.as_deref(), Some("production"));
    assert!(capabilities.is_production());
    shutdown.cancel();
}

#[tokio::test]
async fn capabilities_default_to_no_environment() {
    let (app, shutdown, _mayo_dir) = setup_with_capabilities(
        crate::bun::capabilities::StaticCapabilities::default(),
        false,
    )
    .await;
    let body = get_body(app, "/v1/capabilities").await;
    let capabilities: crate::bun::capabilities::ClusterCapabilities =
        serde_json::from_str(&body).unwrap();
    assert_eq!(capabilities.environment, None);
    assert!(!capabilities.is_production());
    // A standalone node is a cluster of one, and knows it isn't clustered.
    assert!(!capabilities.cluster);
    assert_eq!(capabilities.node_count, 1);
    shutdown.cancel();
}

/// Every route that addresses one app used to check the caller's *role*
/// and stop there, so a legitimately issued token scoped to one namespace
/// could read every other tenant's logs, env, status and metrics (C3).
/// Reads are the interesting half: `stop`/`exec`/`rollback` were scoped
/// from the start, which is what made the gap easy to miss.
#[tokio::test]
async fn scoped_token_is_refused_reading_another_namespace() {
    let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
    for uri in [
        "/v1/status/web/team-b",
        "/v1/logs/web/team-b",
        "/v1/logs/entries/web/team-b",
        "/v1/logs/query/web/team-b",
        "/v1/metrics/app/web/team-b",
        "/v1/snapshots/team-b/web",
        "/v1/deploys/history/web?namespace=team-b",
        "/ui/app/web/team-b",
        "/ui/app/web/team-b/env",
        "/ui/fragment/app/web/team-b/instances",
    ] {
        assert_eq!(
            get_status(app.clone(), uri, Some(&tok)).await,
            StatusCode::FORBIDDEN,
            "{uri} served a namespace the token has no scope for"
        );
    }
    shutdown.cancel();
}

/// The mirror image: the same routes must not start refusing work the
/// token *is* scoped for. (A missing app 404s; what matters is never 403.)
#[tokio::test]
async fn scoped_token_still_reads_inside_its_namespace() {
    let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
    for uri in [
        "/v1/status/web/team-a",
        "/v1/logs/web/team-a",
        "/v1/logs/entries/web/team-a",
        "/v1/metrics/app/web/team-a",
        "/v1/deploys/history/web?namespace=team-a",
        "/ui/app/web/team-a",
        "/ui/app/web/team-a/env",
        "/ui/fragment/app/web/team-a/instances",
    ] {
        assert_ne!(
            get_status(app.clone(), uri, Some(&tok)).await,
            StatusCode::FORBIDDEN,
            "{uri} refused an in-scope read"
        );
    }
    shutdown.cancel();
}

/// The WebSocket log stream needs a real server: `WebSocketUpgrade` is an
/// extractor and rejects a hand-built request with 426 before the handler
/// body runs, so `oneshot` can never reach the scope check. Bind an
/// ephemeral port, do an actual handshake, and the upgrade must be refused.
#[tokio::test]
async fn scoped_token_is_refused_streaming_another_namespaces_logs() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let serving = shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .unwrap();
    });

    let mut request = format!("ws://{address}/v1/ws/logs/web/team-b")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {tok}").parse().unwrap());
    let error = tokio_tungstenite::connect_async(request)
        .await
        .expect_err("the log stream upgraded for an out-of-scope namespace");
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected an HTTP refusal, got {other:?}"),
    }

    shutdown.cancel();
    let _ = server.await;
}

/// The dashboard's live stream, `/v1/ws/events`, carries every tenant's
/// events. It checked nothing: route authorisation lets any token through,
/// and the handler upgraded straight away, so a token scoped to `team-a`
/// streamed every tenant's events. It must refuse the upgrade. A scoped
/// token reads its own events from `/v1/events` instead (#1125).
#[tokio::test]
async fn scoped_token_is_refused_the_live_event_stream() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let serving = shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .unwrap();
    });

    let mut request = format!("ws://{address}/v1/ws/events")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {tok}").parse().unwrap());
    let error = tokio_tungstenite::connect_async(request)
        .await
        .expect_err("the event stream upgraded for a scoped token");
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected an HTTP refusal, got {other:?}"),
    }

    shutdown.cancel();
    let _ = server.await;
}

/// `/v1/logs/sql` takes no app or namespace to check a scope against, and
/// arbitrary SQL can't be rewritten into a tenant-filtered query. A scoped
/// token is refused outright rather than served every tenant's logs (C3).
#[tokio::test]
async fn scoped_token_is_refused_raw_log_sql() {
    let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
    let status = get_status(app, "/v1/logs/sql?q=SELECT%20*%20FROM%20logs", Some(&tok)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// …while an unscoped token keeps the operator query it has always had.
#[tokio::test]
async fn unscoped_token_still_runs_raw_log_sql() {
    let (app, shutdown, tok) =
        setup_with_role("sql-unscoped", crate::sesame::types::ApiRole::Admin).await;
    let status = get_status(app, "/v1/logs/sql?q=SELECT%20*%20FROM%20logs", Some(&tok)).await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// `/v1/logs/export` writes files with the agent's credentials wherever
/// the destination points — Deployer must not reach it.
#[tokio::test]
async fn logs_export_requires_admin() {
    let (app, shutdown, tok) = setup_with_role(
        "logs-export-deployer",
        crate::sesame::types::ApiRole::Deployer,
    )
    .await;
    let status = post_status(
        app,
        "/v1/logs/export",
        &tok,
        r#"{"destination":"/tmp/nowhere"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// An export copies every tenant's logs to wherever the destination
/// points, so an Admin token scoped to some namespaces is refused, as it is
/// on the archive routes beside it.
#[tokio::test]
async fn scoped_admin_is_refused_a_log_export() {
    let (app, shutdown, tok) =
        setup_scoped_with_role("team-a", crate::sesame::types::ApiRole::Admin).await;
    let status = post_status(
        app,
        "/v1/logs/export",
        &tok,
        r#"{"destination":"/tmp/nowhere"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// An Admin token on a node with no log store gets an honest 503, not a
/// silent empty success.
#[tokio::test]
async fn logs_export_without_a_store_is_service_unavailable() {
    let (app, shutdown, tok) =
        setup_with_role("logs-export-nostore", crate::sesame::types::ApiRole::Admin).await;
    let status = post_status(
        app,
        "/v1/logs/export",
        &tok,
        r#"{"destination":"/tmp/nowhere"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    shutdown.cancel();
}

/// F07 part 2: `grep` is a regular expression. One that won't compile is the
/// caller's mistake, so both query routes answer 400 with the reason, not a
/// 500 that reads like a broken store.
#[tokio::test]
async fn an_invalid_grep_pattern_is_a_bad_request() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let store_dir = tempfile::tempdir().unwrap();
    let store = crate::ketchup::log_store::LogStore::new(store_dir.path().to_path_buf());
    let app = router(
        cmd_tx,
        None,
        Some(Arc::new(RwLock::new(store))),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    for uri in [
        "/v1/logs/entries/web/default?grep=%28unclosed",
        "/v1/logs/query/web/default?grep=%28unclosed",
    ] {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&bytes);
        assert!(body.contains("regular expression"), "{uri}: {body}");
    }
}

/// `stream` is `stdout` or `stderr`; anything else is refused on both query
/// routes, and following with a stream filter is refused too, since the
/// raw tail can't honour it.
#[tokio::test]
async fn an_unknown_stream_or_a_followed_stream_filter_is_a_bad_request() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let store_dir = tempfile::tempdir().unwrap();
    let store = crate::ketchup::log_store::LogStore::new(store_dir.path().to_path_buf());
    let app = router(
        cmd_tx,
        None,
        Some(Arc::new(RwLock::new(store))),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    for uri in [
        "/v1/logs/entries/web/default?stream=stdin",
        "/v1/logs/query/web/default?stream=stdin",
        "/v1/logs/web/default?follow=true&stream=stderr",
    ] {
        let status = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
    }
}

/// The export endpoint ships the store's Parquet files to the requested
/// destination under the node's name and persists the Bun-owned export
/// checkpoint (X8), so a repeat export ships nothing new.
#[tokio::test]
async fn logs_export_ships_parquet_and_persists_the_checkpoint() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let store_dir = tempfile::tempdir().unwrap();
    let mut store = crate::ketchup::log_store::LogStore::new(store_dir.path().to_path_buf());
    store.append(
        "web",
        "default",
        crate::ketchup::types::LogStream::Stdout,
        "hello",
    );
    store.flush().await.unwrap();
    let log_store = Some(Arc::new(RwLock::new(store)));

    let app = router(
        cmd_tx, None, log_store, None, None, None, None, None, None, None, None, None, 9117, None,
    );
    let destination = tempfile::tempdir().unwrap();
    let body = serde_json::json!({ "destination": destination.path() }).to_string();

    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/logs/export")
                .header("content-type", "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let outcome: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(outcome["files_exported"], 1, "{outcome}");
    assert_eq!(outcome["checkpoint_saved"], true, "{outcome}");

    // The file landed under the node's subdirectory…
    let node_dir = destination.path().join("local");
    let shipped: Vec<_> = std::fs::read_dir(&node_dir)
        .expect("node subdirectory must exist")
        .flatten()
        .collect();
    assert_eq!(shipped.len(), 1, "one parquet file must be shipped");
    // …and the checkpoint lives with the store, so a second export is a
    // no-op instead of a double-ship.
    assert!(
        store_dir
            .path()
            .join(crate::ketchup::export::CHECKPOINT_FILENAME)
            .exists()
    );
    let repeat = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/logs/export")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(repeat.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let outcome: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(outcome["files_exported"], 0, "{outcome}");
}

/// With log files in the store, a scoped Admin's export is refused before
/// anything happens: nothing reaches the destination and no export
/// checkpoint is saved, so the refusal can't license a prune either. An
/// unscoped Admin's export of the same store to the same place then writes
/// the file and saves the checkpoint.
#[tokio::test]
async fn a_refused_log_export_writes_nothing_and_saves_no_checkpoint() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let store_dir = tempfile::tempdir().unwrap();
    let mut store = crate::ketchup::log_store::LogStore::new(store_dir.path().to_path_buf());
    store.append(
        "web",
        "team-b",
        crate::ketchup::types::LogStream::Stdout,
        "hello",
    );
    store.flush().await.unwrap();
    let log_store = Some(Arc::new(RwLock::new(store)));

    let (unscoped, unscoped_plaintext) =
        named_user_token("ops", crate::sesame::types::ApiRole::Admin);
    let scoped = crate::sesame::token::create_token(
        "team-a-admin",
        crate::sesame::types::ApiRole::Admin,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    let tokens = crate::sesame::auth::new_token_store();
    *tokens.write().await = vec![unscoped, scoped.token];
    let app = router(
        cmd_tx,
        None,
        log_store,
        None,
        None,
        None,
        None,
        Some(tokens),
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    let destination = tempfile::tempdir().unwrap();
    let body = serde_json::json!({ "destination": destination.path() }).to_string();
    let checkpoint = store_dir
        .path()
        .join(crate::ketchup::export::CHECKPOINT_FILENAME);

    let (status, answer) = post_authenticated(
        app.clone(),
        "/v1/logs/export",
        &scoped.plaintext,
        &body,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&answer)
    );
    assert_eq!(
        std::fs::read_dir(destination.path()).unwrap().count(),
        0,
        "a refused export wrote to its destination"
    );
    assert!(!checkpoint.exists(), "a refused export saved a checkpoint");

    let (status, answer) =
        post_authenticated(app, "/v1/logs/export", &unscoped_plaintext, &body, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer)
    );
    let outcome: serde_json::Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(outcome["files_exported"], 1, "{outcome}");
    let shipped = std::fs::read_dir(destination.path().join("local"))
        .unwrap()
        .count();
    assert_eq!(shipped, 1);
    assert!(checkpoint.exists());
}

/// The log archive hands every tenant's logs to whoever asks, so like the
/// export it is Admin-only.
#[tokio::test]
async fn logs_archive_requires_admin() {
    let (app, shutdown, tok) = setup_with_role(
        "logs-archive-deployer",
        crate::sesame::types::ApiRole::Deployer,
    )
    .await;
    for uri in ["/v1/logs/archive", "/v1/logs/archive/logs_000000.parquet"] {
        let status = get_status(app.clone(), uri, Some(&tok)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    shutdown.cancel();
}

/// A token scoped to one namespace can't have a store that holds everyone's
/// logs, whatever its role: there's no filtering a Parquet file.
#[tokio::test]
async fn logs_archive_refuses_a_scoped_admin_token() {
    let created = crate::sesame::token::create_token(
        "logs-archive-scoped-admin",
        crate::sesame::types::ApiRole::Admin,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["a".to_string()]),
        },
        None,
    )
    .unwrap();
    let (app, shutdown) = setup_with_auth(vec![created.token], None).await;
    for uri in ["/v1/logs/archive", "/v1/logs/archive/logs_000000.parquet"] {
        let status = get_status(app.clone(), uri, Some(&created.plaintext)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    shutdown.cancel();
}

/// A router over a log store holding one flushed Parquet file.
async fn router_with_one_parquet_file() -> (Router, tempfile::TempDir) {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let store_dir = tempfile::tempdir().unwrap();
    let mut store = crate::ketchup::log_store::LogStore::new(store_dir.path().to_path_buf());
    store.append(
        "web",
        "default",
        crate::ketchup::types::LogStream::Stdout,
        "hello",
    );
    store.flush().await.unwrap();
    let app = router(
        cmd_tx,
        None,
        Some(Arc::new(RwLock::new(store))),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    (app, store_dir)
}

async fn get_bytes(app: Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

/// A router over `store` whose agent names every app as its own log
/// selection, so the log query routes reach the store (#2382).
fn log_router_over(store: crate::ketchup::log_store::LogStore) -> Router {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(32);
    tokio::spawn(async move {
        while let Some(command) = cmd_rx.recv().await {
            if let AgentCommand::ResolveExecutionLogs {
                app_name,
                instance,
                response,
                ..
            } = command
            {
                let _ = response.send(Ok(crate::bun::agent::LogExecutionSelection {
                    logical_name: app_name,
                    instances: Vec::new(),
                    selected_instance: instance,
                }));
            }
        }
    });
    router(
        cmd_tx,
        None,
        Some(Arc::new(RwLock::new(store))),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    )
}

/// A log store holding `lines` lines of `web` in `default`, unflushed.
fn log_store_with_lines(lines: usize) -> (crate::ketchup::log_store::LogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = crate::ketchup::log_store::LogStore::new(dir.path().to_path_buf());
    for _ in 0..lines {
        store.append(
            "web",
            "default",
            crate::ketchup::types::LogStream::Stdout,
            "x",
        );
    }
    (store, dir)
}

/// #2382: a tail far above the maximum (here `u64::MAX`) is clamped to it,
/// never handed to the query engine as asked.
#[tokio::test]
async fn a_tail_above_the_maximum_is_refused_or_clamped() {
    use crate::ketchup::log_store::MAX_LOG_QUERY_ROWS;
    let (store, _dir) = log_store_with_lines(MAX_LOG_QUERY_ROWS + 5);
    let app = log_router_over(store);
    let (status, body) = get_bytes(
        app,
        "/v1/logs/entries/web/default?tail=18446744073709551615",
    )
    .await;
    if status == StatusCode::BAD_REQUEST {
        return;
    }
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let entries: Vec<LogEntry> = serde_json::from_slice(&body).unwrap();
    assert_eq!(entries.len(), MAX_LOG_QUERY_ROWS);
}

/// #2382: `relish logs` with no `--tail` gets the newest lines up to the
/// default cap, and a warning saying the answer was cut.
#[tokio::test]
async fn a_log_query_cut_at_the_default_cap_says_so() {
    use crate::ketchup::log_store::DEFAULT_LOG_QUERY_ROWS;
    let (store, _dir) = log_store_with_lines(DEFAULT_LOG_QUERY_ROWS + 5);
    let app = log_router_over(store);
    let (status, body) = get_bytes(app.clone(), "/v1/logs/query/web/default").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let result: LogQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.entries.len(), DEFAULT_LOG_QUERY_ROWS);
    assert_eq!(
        result.warnings,
        [LogQueryWarning::Truncated {
            limit: DEFAULT_LOG_QUERY_ROWS
        }]
    );

    // An explicit tail the answer fits is not a cut.
    let (_, body) = get_bytes(app, "/v1/logs/query/web/default?tail=10").await;
    let result: LogQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.entries.len(), 10);
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
}

/// #2449: the metrics handlers held the store's read guard through their
/// queries, so one slow dashboard request stalled the collector's write and
/// every read queued behind it. A write now goes through while a metrics
/// query runs.
#[tokio::test]
async fn the_metrics_query_handler_releases_the_store_before_it_queries() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let dir = tempfile::tempdir().unwrap();
    let mut store = crate::mayo::store::MayoStore::new(dir.path().to_path_buf());
    store.insert(
        &crate::mayo::types::MetricKey::simple("cpu"),
        crate::mayo::types::Sample::at(1, 1.0),
    );
    let gate = Arc::new(crate::mayo::store::QueryGate::default());
    store.set_query_gate(Arc::clone(&gate));
    let mayo = Arc::new(RwLock::new(store));
    let app = router(
        cmd_tx,
        Some(Arc::clone(&mayo)),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    let request = tokio::spawn(get_bytes(app, "/v1/metrics?name=cpu"));
    gate.entered.notified().await;
    let write = tokio::time::timeout(std::time::Duration::from_millis(200), mayo.write()).await;
    assert!(write.is_ok(), "a write waited for the query to finish");
    drop(write);
    gate.release.notify_one();
    let (status, body) = request.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
}

/// #2530: `relish top`'s local rows held the metrics store's read guard
/// through their query, so the collector's write waited for it. A write
/// now goes through while that query runs.
#[tokio::test]
async fn relish_top_releases_the_metrics_store_before_it_queries() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = crate::mayo::store::MayoStore::new(dir.path().to_path_buf());
    store.insert(
        &crate::mayo::types::MetricKey::simple(crate::bun::top::CPU_METRIC),
        crate::mayo::types::Sample::at(1, 1.0),
    );
    let gate = Arc::new(crate::mayo::store::QueryGate::default());
    store.set_query_gate(Arc::clone(&gate));
    let mayo = Arc::new(RwLock::new(store));
    let reader = Arc::clone(&mayo);
    let query = tokio::spawn(async move { super::status::local_top_samples(&reader, 0).await });
    gate.entered.notified().await;
    let write = tokio::time::timeout(std::time::Duration::from_millis(200), mayo.write()).await;
    assert!(
        write.is_ok(),
        "a write waited for relish top's query to finish"
    );
    drop(write);
    // `top` runs a few queries on its snapshot (#2849): let each one through.
    while !query.is_finished() {
        gate.release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    query.await.unwrap();
}

/// #2451: `/v1/metrics/cluster` with no `start` read the whole rollup
/// retention, which is what a dashboard's first request looks like. It now
/// reads the last hour.
#[tokio::test]
async fn a_cluster_query_without_a_start_reads_the_last_hour() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let dir = tempfile::tempdir().unwrap();
    let mut rollups = crate::mayo::rollup_store::RollupStore::new(dir.path().to_path_buf());
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    for timestamp in [60, now - now % 60 - 60] {
        rollups.ingest(&crate::mayo::rollup::NodeRollup {
            node_id: crate::meat::NodeId::new("w1"),
            timestamp,
            part: 0,
            entries: vec![crate::mayo::rollup::RollupEntry {
                metric_name: "cpu".into(),
                labels: std::collections::BTreeMap::new(),
                aggregate: crate::mayo::rollup::RollupAggregate {
                    min: 1.0,
                    max: 1.0,
                    sum: 1.0,
                    count: 1,
                },
            }],
        });
    }
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::new(RwLock::new(rollups))),
        None,
        None,
        9117,
        None,
    );
    let (status, body) = get_bytes(app, "/v1/metrics/cluster?name=cpu").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let result: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.data.len(), 1, "{:?}", result.data);
    assert_eq!(result.data[0].timestamp, now - now % 60 - 60);
}

fn roster_member(name: &str, state: crate::mustard::state::NodeState) -> RosterMember {
    RosterMember {
        info: NodeMembershipInfo {
            node_id: crate::meat::NodeId::new(name),
            address: std::net::SocketAddr::from(([127, 0, 0, 1], 19117)),
            api_advertised: true,
            jobs: None,
        },
        gossip_address: std::net::SocketAddr::from(([127, 0, 0, 1], 19114)),
        state,
        incarnation: 1,
        labels: crate::meat::NodeLabels::Heard(Default::default()),
    }
}

/// #2536: a cluster metric query names the live member whose rollups
/// stopped, and not the one that joined a minute ago. Three nodes have
/// been members for ten minutes; w3's rollup sender stopped eight minutes
/// ago, and w4 has just joined.
#[tokio::test]
async fn a_cluster_query_names_a_member_whose_rollups_stopped() {
    use crate::mustard::state::NodeState::Alive;
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let dir = tempfile::tempdir().unwrap();
    let mut rollups = crate::mayo::rollup_store::RollupStore::new(dir.path().to_path_buf());
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let minute = now - now % 60;
    for (node, timestamp) in [
        ("w1", minute - 60),
        ("w2", minute - 120),
        ("w3", minute - 480),
    ] {
        rollups.ingest(&crate::mayo::rollup::NodeRollup {
            node_id: crate::meat::NodeId::new(node),
            timestamp,
            part: 0,
            entries: Vec::new(),
        });
    }
    let known = KnownMembers::default();
    // Ten minutes, not an hour: a monotonic clock starts at boot, and a
    // fresh CI runner may not have been up for an hour.
    let ten_minutes_ago = std::time::Instant::now() - std::time::Duration::from_secs(600);
    let founders = || {
        ["w1", "w2", "w3"]
            .into_iter()
            .map(|name| roster_member(name, Alive))
            .collect::<Vec<_>>()
    };
    known
        .refresh(founders(), &Default::default(), ten_minutes_ago)
        .await;
    let mut roster = founders();
    roster.push(roster_member("w4", Alive));
    known
        .refresh(roster, &Default::default(), std::time::Instant::now())
        .await;
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::new(RwLock::new(rollups))),
        None,
        None,
        9117,
        None,
    )
    .layer(axum::Extension(known));
    let (status, body) = get_bytes(app, "/v1/metrics/cluster?name=cpu").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let result: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        result.warnings,
        [QueryWarning::NodeSilent {
            node_id: "w3".into(),
            last_seen: Some(minute - 480),
        }]
    );
}

/// A member that was down and comes back joins again: it owes no rollup
/// for the time it was away.
#[tokio::test]
async fn a_member_back_from_down_counts_as_newly_joined() {
    use crate::mustard::state::NodeState::{Alive, Dead};
    let known = KnownMembers::default();
    let start = std::time::Instant::now();
    let later = start + std::time::Duration::from_secs(600);
    let back = start + std::time::Duration::from_secs(1_200);
    let refresh = |state, at| {
        let known = known.clone();
        async move {
            known
                .refresh(
                    vec![roster_member("w1", Alive), roster_member("w2", state)],
                    &Default::default(),
                    at,
                )
                .await;
        }
    };
    refresh(Alive, start).await;
    refresh(Dead, later).await;
    refresh(Alive, back).await;
    let mut joined = known.live_since().await;
    joined.sort_by(|a, b| a.0.0.cmp(&b.0.0));
    assert_eq!(
        joined,
        [
            (crate::meat::NodeId::new("w1"), start),
            (crate::meat::NodeId::new("w2"), back)
        ]
    );
}

/// #2826: a member is unreachable from the first refresh that finds it
/// suspect; going on to dead doesn't restart the clock, being reaped keeps
/// it, and coming back alive clears it.
#[tokio::test]
async fn a_member_is_unreachable_since_it_was_first_seen_not_alive() {
    use crate::mustard::state::NodeState::{Alive, Dead, Suspect};
    let known = KnownMembers::default();
    let start = std::time::Instant::now();
    let at = |seconds| start + std::time::Duration::from_secs(seconds);
    let none = Default::default();
    known
        .refresh(
            vec![roster_member("w1", Alive), roster_member("w2", Alive)],
            &none,
            at(0),
        )
        .await;
    assert!(known.unreachable_since().await.is_empty());
    known
        .refresh(
            vec![roster_member("w1", Alive), roster_member("w2", Suspect)],
            &none,
            at(10),
        )
        .await;
    known
        .refresh(
            vec![roster_member("w1", Alive), roster_member("w2", Dead)],
            &none,
            at(20),
        )
        .await;
    // Gossip reaps it: it's remembered as dead, still since the suspicion.
    known
        .refresh(vec![roster_member("w1", Alive)], &none, at(80))
        .await;
    assert_eq!(
        known.unreachable_since().await,
        [(crate::meat::NodeId::new("w2"), at(10))]
    );
    known
        .refresh(
            vec![roster_member("w1", Alive), roster_member("w2", Alive)],
            &none,
            at(90),
        )
        .await;
    assert!(known.unreachable_since().await.is_empty());
}

/// #1499: `relish logs-export` copies a node's archive to the operator's
/// machine through these two routes. The listing names each Parquet file
/// with its size and SHA-256, the file route serves those exact bytes, and
/// neither touches the node's own export checkpoint.
#[tokio::test]
async fn logs_archive_lists_each_parquet_file_and_serves_its_bytes() {
    let (app, store_dir) = router_with_one_parquet_file().await;
    let (status, body) = get_bytes(app.clone(), "/v1/logs/archive").await;
    assert_eq!(status, StatusCode::OK);
    let listing: crate::ketchup::export::ArchiveListing = serde_json::from_slice(&body).unwrap();
    assert_eq!(listing.node_id, "local");
    assert_eq!(listing.files.len(), 1, "{listing:?}");
    let file = &listing.files[0];
    let on_disk = std::fs::read(store_dir.path().join(&file.name)).unwrap();
    assert_eq!(file.size, on_disk.len() as u64);
    assert_eq!(
        file.sha256,
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&on_disk))
    );

    let (status, served) = get_bytes(app, &format!("/v1/logs/archive/{}", file.name)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(served, on_disk);
    assert!(
        !store_dir
            .path()
            .join(crate::ketchup::export::CHECKPOINT_FILENAME)
            .exists()
    );
}

/// The file route serves only a Parquet file in the store itself: not the
/// checkpoint, not a path that climbs out, not a file that isn't there.
#[tokio::test]
async fn logs_archive_serves_nothing_but_the_stores_parquet_files() {
    let (app, store_dir) = router_with_one_parquet_file().await;
    std::fs::write(store_dir.path().join("_export_checkpoint.json"), b"{}").unwrap();
    for (uri, expected) in [
        (
            "/v1/logs/archive/_export_checkpoint.json",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/logs/archive/..%2Fescape.parquet",
            StatusCode::BAD_REQUEST,
        ),
        ("/v1/logs/archive/..", StatusCode::BAD_REQUEST),
        ("/v1/logs/archive/missing.parquet", StatusCode::NOT_FOUND),
    ] {
        let (status, body) = get_bytes(app.clone(), uri).await;
        assert_eq!(
            status,
            expected,
            "{uri}: {}",
            String::from_utf8_lossy(&body)
        );
    }
}

/// AUTH1 for faults: a Deployer scoped to one namespace clears the role
/// gate but is refused injecting a fault into another tenant's same-named
/// service, before the safety policy is even consulted. `/v1/fault` carries
/// no `{app}` path segment, so the route-matrix scope test can't cover it.
#[tokio::test]
async fn scoped_token_is_refused_faulting_another_namespace() {
    let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
    let body = serde_json::json!({
        "fault_type": { "type": "Pause" },
        "target_service": "web",
        "namespace": "team-b",
        "duration": { "secs": 1, "nanos": 0 },
        "injected_by": "",
    })
    .to_string();
    let (status, body) = post_authenticated(app, "/v1/fault", &tok, &body, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("scope"),
        "expected a scope refusal, got: {text}"
    );
    shutdown.cancel();
}

/// `DELETE /v1/fault` with no `service` clears every workload fault in
/// every namespace for an unscoped token. It refused a scoped token only on
/// the narrower "this service in every namespace" form, so a Deployer scoped
/// to `team-a` could end `team-b`'s fault experiments. A scoped token's
/// clear now reaches only its own scope (#2844; `audit_tests` checks which
/// faults go), it is still refused the service in every namespace, and a
/// cluster-wide admin still clears them all.
#[tokio::test]
async fn scoped_token_is_refused_clearing_every_namespaces_faults() {
    let scoped = crate::sesame::token::create_token(
        "tenant-a-chaos",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    let (admin, admin_plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let capabilities = crate::bun::capabilities::StaticCapabilities {
        test_policy: crate::testkit::safety::ClusterTestPolicy {
            safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                crate::testkit::safety::OperationPermission::InjectWorkloadFaults,
            ]),
            ..crate::testkit::safety::ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    };
    let (app, shutdown) = setup_with_auth_readiness_and_leases(
        vec![scoped.token, admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        capabilities,
        None,
    )
    .await;

    assert_eq!(
        delete_authenticated(app.clone(), "/v1/fault", &scoped.plaintext).await,
        StatusCode::OK,
        "a scoped token could not clear the faults in its scope"
    );
    assert_eq!(
        delete_authenticated(app.clone(), "/v1/fault?service=web", &scoped.plaintext).await,
        StatusCode::FORBIDDEN,
        "a scoped token cleared a service in every namespace"
    );
    assert_eq!(
        delete_authenticated(
            app.clone(),
            "/v1/fault?service=web&namespace=team-a",
            &scoped.plaintext
        )
        .await,
        StatusCode::OK,
        "a scoped token could not clear its own namespace's faults"
    );
    assert_eq!(
        delete_authenticated(app, "/v1/fault", &admin_plaintext).await,
        StatusCode::OK,
        "a cluster-wide admin could not clear every fault"
    );
    shutdown.cancel();
}

/// The cluster-wide metrics endpoints read across every app and namespace,
/// so — like `/v1/logs/sql` — a scoped token is refused (C3) rather than
/// served every tenant's data. `/v1/events` used to be on this list; it now
/// answers a scoped token with its own events only (#1125).
#[tokio::test]
async fn scoped_token_is_refused_cluster_wide_metrics() {
    for path in [
        "/v1/metrics?name=node_cpu_usage_percent",
        "/v1/metrics/summary",
        "/v1/metrics/keys",
        "/v1/metrics/rollup",
        "/v1/metrics/rollup/owned",
        "/v1/metrics/rollup/reporters",
        "/v1/metrics/cluster",
    ] {
        let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
        let status = get_status(app, path, Some(&tok)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "scoped token allowed on {path}"
        );
        shutdown.cancel();
    }
}

/// …while an unscoped token still reaches them.
#[tokio::test]
async fn unscoped_token_still_reads_cluster_wide_metrics_and_events() {
    for path in ["/v1/metrics/keys", "/v1/events"] {
        let (app, shutdown, tok) =
            setup_with_role("metrics-unscoped", crate::sesame::types::ApiRole::ReadOnly).await;
        let status = get_status(app, path, Some(&tok)).await;
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "unscoped token refused on {path}"
        );
        shutdown.cancel();
    }
}

/// Two apps of the same name in different namespaces have coexisted since
/// DEP1; the history endpoint filtered on the bare name, so it returned
/// both tenants' deploys to whoever asked.
#[tokio::test]
async fn deploy_history_is_filtered_by_namespace() {
    use crate::meat::types::AppId;

    let entry = |namespace: &str, image: &str| DeployHistoryEntry {
        app_id: AppId {
            name: "web".to_string(),
            namespace: namespace.to_string(),
        },
        ..sample_history_entry(image)
    };
    let history = Arc::new(RwLock::new(
        vec![entry("team-a", "a:1"), entry("team-b", "b:1")]
            .into_iter()
            .collect::<crate::bun::agent::DeployHistory>(),
    ));
    let (app, shutdown) = setup_with_deploy_history(history).await;

    let body = get_body(app, "/v1/deploys/history/web?namespace=team-a").await;
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    let entries = parsed["history"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "history leaked across namespaces: {body}");
    assert_eq!(entries[0]["image"], "a:1");
    shutdown.cancel();
}

#[tokio::test]
async fn readonly_token_is_refused_mutating_a_snapshot() {
    // AUTH2: snapshot mutation is no longer open to any authenticated
    // caller. A ReadOnly token is refused.
    let (app, shutdown, tok) =
        setup_with_role("auth2-snap", crate::sesame::types::ApiRole::ReadOnly).await;
    let status = post_status(app, "/v1/snapshots/default/web", &tok, "{}").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// B01: a Deployer scoped to `a/web` passes the route's scope check,
/// so the snapshot inputs themselves must not reach outside `a/web`.
/// A traversal volume used to snapshot `b/db`'s volume, and an
/// absolute or `..` name placed a root-owned subvolume anywhere.
#[tokio::test]
async fn scoped_deployer_cannot_escape_its_app_through_snapshot_inputs() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let volumes = crate::grill::volume::VolumeManager::new(volumes_dir.path());
    for (namespace, app) in [("a", "web"), ("b", "db")] {
        volumes
            .create_managed_volume(namespace, app, std::path::Path::new("/data"), None)
            .unwrap();
    }
    let tree = |root: &std::path::Path| {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                if entry.file_type().unwrap().is_dir() {
                    stack.push(entry.path());
                }
                out.push(entry.path());
            }
        }
        out.sort();
        out
    };
    let before = tree(volumes_dir.path());

    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let mut agent = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    tokio::spawn(async move {
        agent.run().await;
    });
    let scope = crate::sesame::types::TokenScope {
        apps: Some(vec!["web".to_string()]),
        namespaces: Some(vec!["a".to_string()]),
    };
    let created = crate::sesame::token::create_token(
        "a-web",
        crate::sesame::types::ApiRole::Deployer,
        scope,
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(created.token);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    let tok = created.plaintext;

    // Refused as invalid input: on a non-btrfs tempdir a merely
    // "unsupported filesystem" 400 would hide that validation never ran.
    let send = |method: &'static str, uri: &'static str, body: String| {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let refused = |(status, body): (StatusCode, String), what: &str| {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {body}");
        assert!(
            body.contains("invalid snapshot request"),
            "{what} was not refused as invalid input: {body}"
        );
    };

    for body in [
        serde_json::json!({ "volume": "/../../b/db/data" }),
        serde_json::json!({ "volume": "../../b/db/data" }),
        serde_json::json!({ "name": "/abs/path" }),
        serde_json::json!({ "name": "../../../../tmp/owned" }),
        serde_json::json!({ "name": "a/b" }),
        serde_json::json!({ "volume": "/data", "name": ".." }),
    ] {
        let what = format!("create {body}");
        refused(
            send("POST", "/v1/snapshots/a/web", body.to_string()).await,
            &what,
        );
    }
    for body in [
        serde_json::json!({ "name": "../../../b/db/data/x" }),
        serde_json::json!({ "name": "1", "volume": "/../../b/db/data" }),
    ] {
        let what = format!("restore {body}");
        refused(
            send("POST", "/v1/snapshots/a/web/restore", body.to_string()).await,
            &what,
        );
    }
    refused(
        send(
            "DELETE",
            "/v1/snapshots/a/web/1?volume=/../../b/db/data",
            String::new(),
        )
        .await,
        "delete",
    );

    assert_eq!(
        tree(volumes_dir.path()),
        before,
        "a refused request touched the volumes directory"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn readonly_token_is_refused_rolling_back() {
    // AUTH2: app rollback now requires a Deployer.
    let (app, shutdown, tok) =
        setup_with_role("auth2-rollback", crate::sesame::types::ApiRole::ReadOnly).await;
    let status = post_status(app, "/v1/rollback/web/default", &tok, "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn dashboard_nodes_fragment_reflects_real_membership() {
    // AUTH7: the nodes fragment lists the live gossip members by name,
    // not a hardcoded empty list.
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let membership = Arc::new(RwLock::new(vec![
        NodeMembershipInfo {
            node_id: crate::meat::NodeId::new("node-alpha"),
            address: "127.0.0.1:9101".parse().unwrap(),
            api_advertised: true,
            jobs: None,
        },
        NodeMembershipInfo {
            node_id: crate::meat::NodeId::new("node-beta"),
            address: "127.0.0.1:9102".parse().unwrap(),
            api_advertised: true,
            jobs: None,
        },
    ]));
    // No token store, so the request is open; membership at position 11.
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(membership),
        None,
        9117,
        None,
    );
    let (status, body) = get(app, "/ui/fragment/nodes").await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("node-alpha"), "html was: {html}");
    assert!(html.contains("node-beta"), "html was: {html}");
    shutdown.cancel();
}

/// Build a router around `council` whose store holds a user token plus a
/// known service token, so AUTH4's system-principal restriction can be
/// exercised end-to-end.
async fn setup_with_service_token(
    tag: &str,
) -> (Router, CancellationToken, Arc<crate::council::CouncilNode>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let council = seeded_council(tag).await;
    // A user token exists so enforcement is on.
    let (token, _pt) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(token);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
        Some(store),
        Some("rbrg_service".to_string()),
        None,
        None,
        None,
        9117,
        None,
    );
    (app, shutdown, council)
}

#[tokio::test]
async fn service_principal_is_refused_from_creating_tokens() {
    // AUTH4: a stolen service token must not mint user tokens.
    let (app, shutdown, _council) = setup_with_service_token("role-system-tok").await;
    let status = post_status(
        app,
        "/v1/token/create",
        "rbrg_service",
        &serde_json::json!({ "name": "x", "role": "deployer" }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn service_principal_is_refused_from_rotating_secrets() {
    // AUTH4: rotating the cluster's key material is not fan-out work.
    let (app, shutdown, _council) = setup_with_service_token("role-system-rot").await;
    let status = post_status(app, "/v1/secret/rotate", "rbrg_service", "{}").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

/// The pre-0.2.0 node-to-node batch endpoints are gone: jobs reach nodes
/// only as task-array grants, so even the service principal finds nothing
/// to dispatch to or report into.
#[tokio::test]
async fn legacy_batch_routes_are_gone() {
    let (app, shutdown, _council) = setup_with_service_token("legacy-batch-routes").await;
    for uri in ["/v1/batch/run", "/v1/batch/1/report"] {
        let status = post_status(
            app.clone(),
            uri,
            "rbrg_service",
            r#"{"batch_id":1,"jobs":[],"job_name":"x","namespace":"default","status":"completed"}"#,
        )
        .await;
        // `/v1/batch/run` still matches the GET-only `/v1/batch/{id}` path,
        // so axum answers 405 there; either way no handler takes the POST.
        assert!(
            matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{uri}: {status}"
        );
    }
    shutdown.cancel();
}

#[tokio::test]
async fn service_principal_is_accepted_on_a_system_route() {
    // AUTH4 must not weaken node-to-node fan-out: the service token still
    // clears a System-tagged route (here the leader's array sync). It passes
    // the auth gate; the sync itself may then fail on its empty body, but not
    // with a 403 (the authorisation refusal).
    let (app, shutdown, _council) = setup_with_service_token("role-system-run").await;
    let status = post_status(
        app,
        "/v1/batch/array/sync",
        "rbrg_service",
        &serde_json::json!({}).to_string(),
    )
    .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn identity_jwks_returns_key_when_council_present() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let council = seeded_council("jwks").await;
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );

    let (status, body) = get(app, "/v1/identity/jwks").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // JWKS response carries at least one key with the seeded OIDC material.
    assert!(
        json["keys"].as_array().is_some_and(|k| !k.is_empty()),
        "expected a JWK, got {json}"
    );
}

#[tokio::test]
async fn identity_jwks_returns_503_without_council() {
    let (app, shutdown) = test_setup();
    let (status, _body) = get(app, "/v1/identity/jwks").await;
    // Single-node mode (no council) is untouched: the endpoint 503s cleanly.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    shutdown.cancel();
}

/// F05 I1: the routes that change who can do what leave an audit event
/// naming the credential that called them. Before, only fault inject and
/// clear did; a token could be minted or a secret key rotated with no trace.
#[tokio::test]
async fn trust_changing_routes_record_who_called_them() {
    let (admin, plaintext) = named_user_token("root-op", crate::sesame::types::ApiRole::Admin);
    let council = seeded_council_with_ikm("audit-trust").await;
    let token_store = crate::sesame::auth::new_token_store();
    *token_store.write().await = vec![admin];
    let events = Arc::new(RwLock::new(crate::bun::events::EventStore::new()));
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&council)),
        Some(token_store),
        None,
        None,
        None,
        None,
        9117,
        Some(Arc::clone(&events)),
    );

    let mut minted = Vec::new();
    for (uri, body) in [
        ("/v1/token/create", r#"{"name":"ci-bot","role":"deployer"}"#),
        ("/v1/token/revoke", r#"{"name":"ci-bot"}"#),
        ("/v1/join-token/create", r#"{"node_id":"node-7"}"#),
        ("/v1/secret/rotate", ""),
        ("/v1/secret/rotate", r#"{"finalize":true}"#),
    ] {
        let (status, response) = post_authenticated(app.clone(), uri, &plaintext, body, None).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{uri}: {}",
            String::from_utf8_lossy(&response)
        );
        minted.push(String::from_utf8_lossy(&response).into_owned());
    }

    let recorded = events.read().await.recent(20, None, None);
    let actions: Vec<&str> = recorded
        .iter()
        .filter_map(|event| event.action.as_deref())
        .collect();
    assert_eq!(
        actions,
        [
            "token.created",
            "token.revoked",
            "join_token.created",
            "secret.rotated",
            "secret.rotation_finalised",
        ]
    );
    for event in &recorded {
        assert!(
            event
                .principal
                .as_deref()
                .is_some_and(|principal| principal.starts_with("token:")),
            "{event:?}"
        );
        assert_eq!(
            event.details.get("token_name").map(String::as_str),
            Some("root-op"),
            "{event:?}"
        );
    }
    assert_eq!(
        recorded[0].details.get("token").map(String::as_str),
        Some("ci-bot")
    );
    assert_eq!(
        recorded[2].details.get("node_id").map(String::as_str),
        Some("node-7")
    );
    // No credential the routes handed back appears in any event.
    let all_events = serde_json::to_string(&recorded).unwrap();
    for response in &minted {
        let json: serde_json::Value = serde_json::from_str(response).unwrap_or_default();
        for field in ["token", "join_token", "token_plaintext"] {
            if let Some(secret) = json.get(field).and_then(|value| value.as_str()) {
                assert!(!all_events.contains(secret), "{field} leaked into an event");
            }
        }
    }
}

#[tokio::test]
async fn token_create_writes_to_raft_and_returns_plaintext() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let council = seeded_council("tokencreate").await;
    // The nodes have a service token (a master key), so the first API
    // token doesn't lock them out (#1248).
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&council)),
        None,
        Some("rbrg_service".into()),
        None,
        None,
        None,
        9117,
        None,
    );

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/token/create")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "name": "ci-bot", "role": "deployer" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let plaintext = json["token"].as_str().unwrap();
    assert!(plaintext.starts_with("rbrg_"), "got {plaintext}");

    // The token landed in Raft, and the returned plaintext validates
    // against the stored hash.
    let stored = council.security_state().await.api_tokens.clone();
    let token = stored.iter().find(|t| t.name == "ci-bot").unwrap();
    assert!(crate::sesame::token::validate_token(plaintext, token).is_ok());
}

/// #1248: on a plaintext cluster with no master key, the nodes have no
/// service token and get in only while no credential exists. The first
/// API token would end that, and every placement poll and rollout report
/// after it would get 401, so the API refuses to create it and names the
/// setting that fixes it. Nothing reaches Raft.
#[tokio::test]
async fn the_first_token_is_refused_while_the_nodes_have_no_service_token() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let council = seeded_council("tokencreate-no-key").await;
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&council)),
        Some(crate::sesame::auth::new_token_store()),
        None,
        None,
        None,
        None,
        9117,
        None,
    );

    let response = app
        .oneshot(
            axum::http::Request::post("/v1/token/create")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "name": "first-admin", "role": "admin" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let message = String::from_utf8_lossy(&body);
    assert!(message.contains("[security] master_key_path"), "{message}");
    assert!(message.contains("401"), "{message}");
    assert!(council.security_state().await.api_tokens.is_empty());
}

#[tokio::test]
async fn join_token_create_returns_two_distinct_plaintexts_and_stores_only_hashes() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let council = seeded_council("join-token-create").await;
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&council)),
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );

    let mut plaintexts = Vec::new();
    for index in 0..2 {
        let node_id = format!("node-{:02}", index + 2);
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/join-token/create")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "ttl_seconds": 900, "node_id": node_id }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        plaintexts.push(json["token"].as_str().unwrap().to_string());
    }
    assert_ne!(plaintexts[0], plaintexts[1]);

    let stored = council.security_state().await.join_tokens.clone();
    assert_eq!(stored.len(), 2, "init mints none; two new tokens");
    for plaintext in &plaintexts {
        assert!(
            stored
                .iter()
                .any(|token| crate::sesame::ca::verify_join_token(plaintext, &token.token_hash)),
            "returned token must match one committed hash"
        );
    }
    let serialised = serde_json::to_string(&stored).unwrap();
    assert!(plaintexts.iter().all(|token| !serialised.contains(token)));
}

#[tokio::test]
async fn token_list_returns_seeded_tokens() {
    use crate::council::types::RaftRequest;
    use crate::sesame::token::create_token;
    use crate::sesame::types::{ApiRole, TokenScope};

    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let council = seeded_council("tokenlist").await;
    let created = create_token("ci-bot", ApiRole::Deployer, TokenScope::default(), None).unwrap();
    council
        .write(RaftRequest::CreateApiToken(created.token))
        .await
        .unwrap();

    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    let (status, body) = get(app, "/v1/token/list").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = json["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"ci-bot"), "expected ci-bot in {json}");
}

#[tokio::test]
async fn health_endpoint_returns_200() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    // A standalone node has no council to vote in.
    assert_eq!(json["council_voter"], false);
    shutdown.cancel();
}

/// #694: `relish council recover` asks each persisted voter's unauthenticated
/// health endpoint whether it still serves a council.
#[tokio::test]
async fn health_says_whether_this_node_is_a_council_voter() {
    use crate::council::fence::RecoveryFence;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo, RecoveryClaim};

    async fn council(initialised: bool, fence: RecoveryFence) -> crate::council::CouncilNode {
        let router = InMemoryRaftRouter::new();
        let node = crate::council::CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(1, &node).await;
        if initialised {
            let info = CouncilNodeInfo::new("127.0.0.1:9444".parse().unwrap(), "node-1");
            node.initialize(std::collections::BTreeMap::from([(1, info)]))
                .await
                .unwrap();
        }
        node.with_recovery_fence(fence)
    }

    let voter = council(true, RecoveryFence::serving(0)).await;
    assert!(super::node_info::serves_as_council_voter(&voter));

    let worker = council(false, RecoveryFence::serving(0)).await;
    assert!(!super::node_info::serves_as_council_voter(&worker));

    let fence = RecoveryFence::serving(0);
    fence.observe_peer(RecoveryClaim { epoch: 1, id: None });
    let fenced = council(true, fence).await;
    assert!(!super::node_info::serves_as_council_voter(&fenced));
}

/// Parse SSE events from a response body. Each event is a line
/// starting with "data:" followed by JSON.
fn parse_sse_events(body: &[u8]) -> Vec<super::ApplyEvent> {
    let text = String::from_utf8_lossy(body);
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str(data.trim()).ok())
        .collect()
}

#[tokio::test]
async fn apply_deploys_workloads() {
    let (app, shutdown) = test_setup();

    let config_toml = r#"
            [app.web]
            image = "myapp:v1"
            port = 8080
        "#;

    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/apply")
                .header("content-type", "text/plain")
                .body(Body::from(config_toml))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let events = parse_sse_events(&body);

    let operation_id = match events.first().expect("no SSE events in response") {
        super::ApplyEvent::Accepted { operation_id } => operation_id.clone(),
        other => panic!("expected Accepted event first, got {other:?}"),
    };

    // Should end with a Complete event
    let last = events.last().expect("no SSE events in response");
    match last {
        super::ApplyEvent::Complete { created, .. } => assert_eq!(*created, 1),
        other => panic!("expected Complete event, got {other:?}"),
    }

    let (status, body) = get(app.clone(), "/v1/deploys/active").await;
    assert_eq!(status, StatusCode::OK);
    let active: crate::bun::deploy_operations::ActiveDeployOperations =
        serde_json::from_slice(&body).unwrap();
    assert!(active.active_deploys.is_empty());

    let (status, body) = get(app, "/v1/deploys/operations").await;
    assert_eq!(status, StatusCode::OK);
    let operations: crate::bun::deploy_operations::DeployOperationSnapshot =
        serde_json::from_slice(&body).unwrap();
    assert_eq!(operations.history.len(), 1);
    assert_eq!(operations.history[0].id.as_str(), operation_id);
    assert_eq!(
        operations.history[0].outcome,
        Some(crate::bun::deploy_operations::DeployOperationOutcome::Completed)
    );

    shutdown.cancel();
}

#[tokio::test]
async fn apply_invalid_config_returns_400() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/apply")
                .body(Body::from("this is not valid toml [[["))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    shutdown.cancel();
}

/// #2296: the spec read's `[redacted]` placeholder, applied back, would
/// replace the real value, so the apply endpoint refuses it by name.
#[tokio::test]
async fn apply_refuses_the_redaction_placeholder_as_a_value() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/apply")
                .body(Body::from(
                    "[app.web]\nimage = \"web:v1\"\n[app.web.env]\nDB_PASSWORD = \"[redacted]\"\n",
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("app web: env DB_PASSWORD is the redaction placeholder"),
        "{body}"
    );
    shutdown.cancel();
}

/// #2114: a standalone node has no second node to hold a standby, so it
/// refuses `[standby]` by name rather than accept a copy nobody makes.
#[tokio::test]
async fn a_standalone_node_refuses_a_standby_by_name() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/apply")
                .body(Body::from(
                    "[app.db]\nimage = \"postgres:17\"\n[[app.db.volumes]]\npath = \"/data\"\n\
                     [app.db.standby]\nmax_loss = \"5m\"\n",
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("app \\\"db\\\" has [standby], which needs a cluster"),
        "{body}"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn cluster_status_refuses_to_report_success_when_a_member_is_unreachable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // Keep the port reserved but never serve HTTP: the entire response
    // (including its body) must have a deadline.
    let (cmd_tx, mut cmd_rx) = mpsc::channel(2);
    let worker = tokio::spawn(async move {
        if let Some(AgentCommand::Status { response }) = cmd_rx.recv().await {
            let _ = response.send(Vec::new());
        }
    });
    let members = Arc::new(RwLock::new(vec![NodeMembershipInfo {
        node_id: crate::meat::NodeId::new("unresponsive"),
        address,
        api_advertised: true,
        jobs: None,
    }]));
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(members),
        None,
        9117,
        None,
    );
    // The per-member deadline is a Tokio timer, so paused time reaches
    // it as soon as the request is idle on the silent socket instead of
    // waiting five real seconds. The 7 s guard still fires later, so a
    // missing deadline fails rather than passes.
    tokio::time::pause();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(7),
        app.oneshot(
            axum::http::Request::builder()
                .uri("/v1/status?cluster=true")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("status must be bounded")
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["error"].as_str().unwrap().contains("unresponsive"));
    worker.await.unwrap();
    drop(listener);
}

/// The cluster fan-out authenticates to peers with the node's own service
/// token, which sees everything. What comes back must still be trimmed
/// to the *caller's* scope, locally and cluster-wide (T1.9).
#[tokio::test]
async fn namespace_scoped_token_sees_only_its_namespace_in_status() {
    let status = |id: &str, namespace: &str| -> InstanceStatus {
        serde_json::from_value(serde_json::json!({
            "id": id, "app_name": "web", "namespace": namespace, "state": "ready",
            "restart_count": 0, "host_port": null, "pid": null
        }))
        .unwrap()
    };
    let peer_statuses = vec![status("peer-a", "team-a"), status("peer-b", "team-b")];
    let peer = Router::new().route(
        "/v1/status",
        axum::routing::get(move || {
            let statuses = peer_statuses.clone();
            async move { Json(statuses) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_address = listener.local_addr().unwrap();
    let peer_server = tokio::spawn(async move {
        axum::serve(listener, peer).await.unwrap();
    });

    let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
    let local_statuses = vec![status("local-a", "team-a"), status("local-b", "team-b")];
    let worker = tokio::spawn(async move {
        while let Some(command) = cmd_rx.recv().await {
            if let AgentCommand::Status { response } = command {
                let _ = response.send(local_statuses.clone());
            }
        }
    });
    let created = crate::sesame::token::create_token(
        "tenant-a-reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(created.token);
    let members = Arc::new(RwLock::new(vec![NodeMembershipInfo {
        node_id: crate::meat::NodeId::new("peer"),
        address: peer_address,
        api_advertised: true,
        jobs: None,
    }]));
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(store),
        None,
        None,
        Some(members),
        None,
        9117,
        None,
    );

    let (code, body) = get_authenticated(app.clone(), "/v1/status", &created.plaintext).await;
    assert_eq!(code, StatusCode::OK);
    let local: Vec<InstanceStatus> = serde_json::from_slice(&body).unwrap();
    let local_ids: Vec<_> = local.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(local_ids, ["local-a"]);

    let (code, body) = get_authenticated(app, "/v1/status?cluster=true", &created.plaintext).await;
    assert_eq!(code, StatusCode::OK);
    let cluster: Vec<crate::bun::agent::ClusterInstanceStatus> =
        serde_json::from_slice(&body).unwrap();
    let mut cluster_ids: Vec<_> = cluster.iter().map(|s| s.instance.id.as_str()).collect();
    cluster_ids.sort_unstable();
    assert_eq!(cluster_ids, ["local-a", "peer-a"]);

    peer_server.abort();
    worker.abort();
}

/// A router whose node runs `alpha-web` in `team-a` and `bravo-db` in
/// `team-b`, with a peer running one more instance of each, and whose
/// store holds the given tokens. The dashboard pages read all of it.
async fn setup_two_tenant_dashboard(
    tokens: Vec<crate::sesame::types::ApiToken>,
) -> (
    Router,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
) {
    let status = |id: &str, app: &str, namespace: &str| -> InstanceStatus {
        serde_json::from_value(serde_json::json!({
            "id": id, "app_name": app, "namespace": namespace, "state": "ready",
            "restart_count": 0, "host_port": null, "pid": null
        }))
        .unwrap()
    };
    let peer_statuses = vec![
        status("peer-alpha-0", "alpha-web", "team-a"),
        status("peer-bravo-0", "bravo-db", "team-b"),
    ];
    let peer = Router::new().route(
        "/v1/status",
        axum::routing::get(move || {
            let statuses = peer_statuses.clone();
            async move { Json(statuses) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_address = listener.local_addr().unwrap();
    let peer_server = tokio::spawn(async move {
        axum::serve(listener, peer).await.unwrap();
    });

    let desired = |app: &str, namespace: &str| -> crate::bun::diagnostics::DesiredAppEvidence {
        serde_json::from_value(serde_json::json!({
            "app": app, "namespace": namespace, "desired_replicas": 2,
            "scheduled_replicas": 2, "service_port": null
        }))
        .unwrap()
    };
    let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
    let local_statuses = vec![
        status("local-alpha-1", "alpha-web", "team-a"),
        status("local-bravo-1", "bravo-db", "team-b"),
    ];
    let desired_apps = vec![
        desired("alpha-web", "team-a"),
        desired("bravo-db", "team-b"),
    ];
    let worker = tokio::spawn(async move {
        while let Some(command) = cmd_rx.recv().await {
            match command {
                AgentCommand::Status { response } => {
                    let _ = response.send(local_statuses.clone());
                }
                AgentCommand::DesiredApps { response } => {
                    let _ = response.send(desired_apps.clone());
                }
                _ => {}
            }
        }
    });
    let store = crate::sesame::auth::new_token_store();
    store.write().await.extend(tokens);
    let members = Arc::new(RwLock::new(vec![NodeMembershipInfo {
        node_id: crate::meat::NodeId::new("peer"),
        address: peer_address,
        api_advertised: true,
        jobs: None,
    }]));
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(store),
        None,
        None,
        Some(members),
        None,
        9117,
        None,
    );
    (app, peer_server, worker)
}

/// The dashboard pages that list apps or instances (`/`, the apps
/// fragment, and a node's page, this node's or a peer's) trim their rows
/// to the caller's scope, as `/v1/status` does. Their routes name no app,
/// so the per-app scope check never ran on them: a token scoped to
/// `team-a`, or the dashboard session made from it, listed every
/// namespace's apps and instances.
#[tokio::test]
async fn namespace_scoped_token_sees_only_its_namespace_on_the_dashboard() {
    let scoped = crate::sesame::token::create_token(
        "tenant-a-viewer",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    let (app, peer_server, worker) = setup_two_tenant_dashboard(vec![scoped.token]).await;

    for (uri, expected) in [
        ("/", "alpha-web"),
        ("/ui/fragment/apps", "alpha-web"),
        ("/ui/node/local", "local-alpha-1"),
        ("/ui/node/peer", "peer-alpha-0"),
    ] {
        let (code, body) = get_authenticated(app.clone(), uri, &scoped.plaintext).await;
        assert_eq!(code, StatusCode::OK, "{uri}");
        let body = String::from_utf8(body).unwrap();
        assert!(
            body.contains(expected),
            "{uri} hid the token's own namespace"
        );
        assert!(
            !body.contains("bravo-db") && !body.contains("team-b"),
            "{uri} showed another namespace's workloads"
        );
    }

    peer_server.abort();
    worker.abort();
}

/// …while a cluster-wide token still sees every namespace there.
#[tokio::test]
async fn unscoped_token_sees_every_namespace_on_the_dashboard() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, peer_server, worker) = setup_two_tenant_dashboard(vec![token]).await;

    for (uri, expected) in [
        ("/", ["alpha-web", "bravo-db"]),
        ("/ui/fragment/apps", ["alpha-web", "bravo-db"]),
        ("/ui/node/local", ["local-alpha-1", "local-bravo-1"]),
        ("/ui/node/peer", ["peer-alpha-0", "peer-bravo-0"]),
    ] {
        let (code, body) = get_authenticated(app.clone(), uri, &plaintext).await;
        assert_eq!(code, StatusCode::OK, "{uri}");
        let body = String::from_utf8(body).unwrap();
        for name in expected {
            assert!(body.contains(name), "{uri} is missing {name}");
        }
    }

    peer_server.abort();
    worker.abort();
}

/// A router whose alert evaluator has one rule firing on three series: an
/// app in `team-a`, an app in `team-b` and a node, which belongs to no
/// tenant. Its store holds `tokens`.
async fn setup_alerts_in_two_tenants(tokens: Vec<crate::sesame::types::ApiToken>) -> Router {
    use crate::mayo::alert::{AlertEvaluator, AlertOperator, AlertRule, AlertSeverity};
    use crate::mayo::types::MetricKey;
    let series = |labels: &[(&str, &str)]| {
        MetricKey::with_labels(
            "process_cpu_percent",
            labels
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        )
    };
    let observed = std::collections::HashMap::from([
        (series(&[("app", "team-a/alpha-web")]), 95.0),
        (series(&[("app", "team-b/bravo-db")]), 95.0),
        (series(&[("node", "node-7")]), 95.0),
    ]);
    let mut evaluator = AlertEvaluator::new(vec![AlertRule {
        name: "cpu-high".to_string(),
        metric_name: "process_cpu_percent".to_string(),
        threshold: 80.0,
        operator: AlertOperator::GreaterThan,
        for_duration: std::time::Duration::ZERO,
        severity: AlertSeverity::Warning,
        description: "CPU over 80%".to_string(),
    }]);
    // Pending on the first evaluation, firing on the second.
    evaluator.evaluate(&observed);
    evaluator.evaluate(&observed);
    assert_eq!(evaluator.firing_alerts().len(), 3);
    let store = crate::sesame::auth::new_token_store();
    store.write().await.extend(tokens);
    let (cmd_tx, _cmd_rx) = mpsc::channel(4);
    router(
        cmd_tx,
        None,
        None,
        None,
        None,
        Some(Arc::new(RwLock::new(evaluator))),
        None,
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        None,
    )
}

/// The dashboard's alert panel and `/v1/alerts` show a scoped caller only
/// the alerts on its own apps: not another namespace's, and not a node's,
/// which names no namespace. A cluster-wide token still sees all three.
#[tokio::test]
async fn namespace_scoped_token_sees_only_its_namespaces_alerts() {
    let scoped = crate::sesame::token::create_token(
        "tenant-a-alerts",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    let (admin, admin_plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let app = setup_alerts_in_two_tenants(vec![scoped.token, admin]).await;

    for uri in ["/ui/fragment/alerts", "/v1/alerts"] {
        let (code, body) = get_authenticated(app.clone(), uri, &scoped.plaintext).await;
        assert_eq!(code, StatusCode::OK, "{uri}");
        let body = String::from_utf8(body).unwrap();
        assert!(
            body.contains("alpha-web"),
            "{uri} hid the token's own alert"
        );
        assert!(
            !body.contains("bravo-db") && !body.contains("node-7"),
            "{uri} showed an alert outside the token's scope: {body}"
        );

        let (code, body) = get_authenticated(app.clone(), uri, &admin_plaintext).await;
        assert_eq!(code, StatusCode::OK, "{uri}");
        let body = String::from_utf8(body).unwrap();
        for name in ["alpha-web", "bravo-db", "node-7"] {
            assert!(body.contains(name), "{uri} is missing {name} for an admin");
        }
    }
}

/// The registry holds a scoped token to `<namespace>/<app>` repositories
/// in its scope; the image list follows the same rule.
#[tokio::test]
async fn namespace_scoped_token_lists_only_its_namespace_images() {
    use crate::pickle::types::{Digest, ImageManifest, LayerDescriptor};
    let mut catalog = ManifestCatalog::default();
    for (index, repository) in ["team-a/web", "team-b/web", "web"].iter().enumerate() {
        let digest = Digest::from_sha256_hex(&format!("{index:064x}"));
        catalog.manifests.insert(
            format!("{repository}@{}", digest.as_str()),
            ImageManifest {
                digest: digest.clone(),
                config: LayerDescriptor {
                    digest,
                    size: 2,
                    media_type: "application/vnd.oci.image.config.v1+json".into(),
                    platform: None,
                },
                layers: Vec::new(),
                repository: repository.to_string(),
                tags: ["v1".to_string()].into(),
                total_size: 2,
                pushed_at: std::time::SystemTime::UNIX_EPOCH,
                pushed_by: 1,
                signature: None,
            },
        );
    }
    let scoped = crate::sesame::token::create_token(
        "team-a-puller",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".into()]),
        },
        None,
    )
    .unwrap();
    let unscoped = crate::sesame::token::create_token(
        "puller",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(scoped.token);
    store.write().await.push(unscoped.token);
    let (cmd_tx, _cmd_rx) = mpsc::channel(4);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        Some(Arc::new(RwLock::new(catalog))),
        None,
        None,
        Some(store),
        None,
        None,
        None,
        None,
        9117,
        None,
    );

    let repositories = |body: Vec<u8>| -> Vec<String> {
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let mut names: Vec<String> = json["images"]
            .as_array()
            .unwrap()
            .iter()
            .map(|image| image["repository"].as_str().unwrap().to_string())
            .collect();
        names.sort_unstable();
        names
    };
    let (code, body) = get_authenticated(app.clone(), "/v1/images", &scoped.plaintext).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(repositories(body), ["team-a/web"]);
    let (code, body) = get_authenticated(app, "/v1/images", &unscoped.plaintext).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(repositories(body), ["team-a/web", "team-b/web", "web"]);
}

/// #326: the council's record of why an app isn't placed reaches every
/// reader of desired-app evidence (`relish apps`, `inspect`, `wtf`
/// and the dashboard).
#[test]
fn council_app_evidence_carries_the_quota_block() {
    let mut desired = crate::council::types::DesiredState::default();
    let greedy = crate::meat::types::AppId::new("greedy", "prod");
    let fine = crate::meat::types::AppId::new("fine", "prod");
    let spec: crate::config::app::AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
    desired.apps.insert(greedy.clone(), spec.clone());
    desired.apps.insert(fine.clone(), spec);
    let reason = crate::meat::quota::QuotaError::MaxAppsExceeded {
        namespace: "prod".into(),
        current: 1,
        limit: 1,
    };
    desired.quota_blocked.insert(greedy, reason.clone());

    let evidence = council_app_evidence(&desired, None, &Default::default());
    assert_eq!(evidence[0].app, "fine");
    assert_eq!(evidence[0].blocked, None);
    assert_eq!(evidence[1].app, "greedy");
    assert_eq!(evidence[1].blocked, Some(reason));
}

/// #3238: an app whose replicas run on a draining node, and whose
/// replacements no other node can take, carries those replicas with the
/// scheduler's reason and the labels it looked for, so `relish apps` can
/// say it's the replacements that can't be placed, not the app.
#[test]
fn council_app_evidence_carries_the_replicas_a_drain_cannot_replace() {
    let mut desired = crate::council::types::DesiredState::default();
    let pinned = crate::meat::types::AppId::new("pin-web", "default");
    desired.apps.insert(
        pinned.clone(),
        toml::from_str("image = \"x:1\"\nreplicas = 2\n[placement]\nrequired = [\"pin=yes\"]\n")
            .unwrap(),
    );
    let on_n1 = |ordinal| crate::meat::types::Placement {
        node_id: crate::meat::types::NodeId::new("n1"),
        resources: Default::default(),
        ordinal,
    };
    desired
        .scheduling
        .insert(pinned.clone(), vec![on_n1(0), on_n1(1)]);
    desired.unschedulable.insert(
        pinned,
        crate::meat::types::Unschedulable {
            placed: 0,
            wanted: 2,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch,
        },
    );
    // Not draining yet: the shortfall is the app's own.
    assert!(
        council_app_evidence(&desired, None, &Default::default())[0]
            .drain_waiting
            .is_empty()
    );

    desired.drains.insert(
        "n1".to_string(),
        crate::cluster::drain::DrainRecord {
            set_by: "alice".into(),
            owner: crate::cluster::drain::DrainOwner::Operator,
            started_at_unix_secs: 100,
            timeout_secs: 60,
            force: false,
            forced_stops: Vec::new(),
            move_volumes: false,
        },
    );
    let evidence = council_app_evidence(&desired, None, &Default::default());
    let waiting = &evidence[0].drain_waiting;
    let ordinals: Vec<u32> = waiting.iter().map(|wait| wait.ordinal).collect();
    assert_eq!(ordinals, [0, 1]);
    assert_eq!(
        waiting[0].why(),
        "no ready node has its required labels (pin=yes)"
    );
}

/// #2880: an app with a CPU autoscaler carries the replicas it wants (its
/// override once it has scaled) and its max, so `wtf` can tell throttling
/// the autoscaler answers from throttling nothing will. A memory autoscaler
/// doesn't answer CPU, and an app without one carries none.
#[test]
fn council_app_evidence_carries_the_cpu_autoscaler() {
    let mut desired = crate::council::types::DesiredState::default();
    let autoscaled = |metric: &str| -> crate::config::app::AppSpec {
        toml::from_str(&format!(
            "image = \"x:1\"\nreplicas = 1\n[autoscale]\nmetric = \"{metric}\"\n\
             target = \"60%\"\nmin = 1\nmax = 3\n"
        ))
        .unwrap()
    };
    let cpu = crate::meat::types::AppId::new("cpu", "prod");
    let memory = crate::meat::types::AppId::new("memory", "prod");
    let plain = crate::meat::types::AppId::new("plain", "prod");
    desired.apps.insert(cpu.clone(), autoscaled("cpu"));
    desired.apps.insert(memory, autoscaled("memory"));
    desired
        .apps
        .insert(plain, toml::from_str(r#"image = "x:1""#).unwrap());

    let evidence = council_app_evidence(&desired, None, &Default::default());
    assert_eq!(
        evidence[0].cpu_autoscale,
        Some(crate::bun::diagnostics::CpuAutoscaleEvidence {
            replicas: 1,
            max: 3
        })
    );
    assert_eq!(evidence[1].cpu_autoscale, None);
    assert_eq!(evidence[2].cpu_autoscale, None);

    desired.autoscale_overrides.push((cpu.to_string(), 2));
    assert_eq!(
        council_app_evidence(&desired, None, &Default::default())[0].cpu_autoscale,
        Some(crate::bun::diagnostics::CpuAutoscaleEvidence {
            replicas: 2,
            max: 3
        })
    );
}

/// #2895: an autoscaled app's desired replicas are what the scheduler
/// targets, the autoscaler's override, not the spec's `replicas`, so
/// `wtf`, `status`, `apps` and `inspect` judge it against the right count.
/// Before it has scaled, the spec's count stands.
#[test]
fn council_app_evidence_desires_the_autoscalers_count() {
    let mut desired = crate::council::types::DesiredState::default();
    let web = crate::meat::types::AppId::new("web", "prod");
    let spec: crate::config::app::AppSpec = toml::from_str(
        "image = \"x:1\"\nreplicas = 1\n[autoscale]\nmetric = \"cpu\"\n\
         target = \"60%\"\nmin = 1\nmax = 3\n",
    )
    .unwrap();
    desired.apps.insert(web.clone(), spec);
    assert_eq!(
        council_app_evidence(&desired, None, &Default::default())[0].desired_replicas,
        1
    );

    desired.autoscale_overrides.push((web.to_string(), 3));
    assert_eq!(
        council_app_evidence(&desired, None, &Default::default())[0].desired_replicas,
        3
    );
}

/// A stopped autoscaled app shows its file's `replicas` as its desired
/// count, not the autoscaler's last target, which the council keeps
/// (maintainer decision, 10 December 2026).
#[test]
fn council_app_evidence_desires_the_files_count_for_a_stopped_autoscaled_app() {
    let mut desired = crate::council::types::DesiredState::default();
    let web = crate::meat::types::AppId::new("web", "prod");
    let spec: crate::config::app::AppSpec = toml::from_str(
        "image = \"x:1\"\nreplicas = 1\n[autoscale]\nmetric = \"cpu\"\n\
         target = \"60%\"\nmin = 1\nmax = 3\n",
    )
    .unwrap();
    desired.apps.insert(web.clone(), spec);
    desired.autoscale_overrides.push((web.to_string(), 3));
    desired.stopped_apps.insert(web);

    assert_eq!(
        council_app_evidence(&desired, None, &Default::default())[0].desired_replicas,
        1
    );
}

/// #3454: a volume app that waits for its home's labels carries the home and
/// how long they've been missing.
#[test]
fn council_app_evidence_names_the_volume_home_whose_labels_are_unheard() {
    let mut desired = crate::council::types::DesiredState::default();
    let db = crate::meat::types::AppId::new("db", "prod");
    let spec: crate::config::app::AppSpec = toml::from_str(
        "image = \"x:1\"\nplacement = { required = [\"disk=ssd\"] }\n[[volumes]]\npath = \"/data\"\n",
    )
    .unwrap();
    desired.apps.insert(db.clone(), spec);
    desired
        .last_placed_nodes
        .insert(db, vec![crate::meat::NodeId::new("node-2")]);
    let live: std::collections::HashSet<String> = ["node-1", "node-2"].map(String::from).into();
    let mut known = super::node_info::LeaderKnowledge::default();
    known
        .labels_unheard_secs
        .insert(crate::meat::NodeId::new("node-2"), 75);
    let evidence = council_app_evidence(&desired, Some(&live), &known);
    assert_eq!(
        evidence[0].volume_home_unheard,
        Some(crate::bun::diagnostics::UnheardVolumeHome {
            node: "node-2".to_string(),
            for_secs: 75
        })
    );
    assert_eq!(evidence[0].volume_home_away, None);
}

/// #423: a volume app whose home node is out of the cluster carries that
/// node, so status, inspect, the dashboard and wtf can say what it waits
/// for. A decommissioned home, a live one, or a stopped app carries none.
#[test]
fn council_app_evidence_names_the_volume_home_an_app_waits_for() {
    let mut desired = crate::council::types::DesiredState::default();
    let db = crate::meat::types::AppId::new("db", "prod");
    let spec: crate::config::app::AppSpec =
        toml::from_str("image = \"x:1\"\n[[volumes]]\npath = \"/data\"\n").unwrap();
    desired.apps.insert(db.clone(), spec);
    desired.scheduling.insert(
        db.clone(),
        vec![crate::meat::types::Placement {
            node_id: crate::meat::NodeId::new("node-2"),
            resources: crate::meat::Resources::new(100, 0, 0),
            ordinal: 0,
        }],
    );
    let live: std::collections::HashSet<String> = ["node-1".to_string()].into();

    let away = |desired: &crate::council::types::DesiredState| {
        council_app_evidence(desired, Some(&live), &Default::default())[0]
            .volume_home_away
            .clone()
    };
    assert_eq!(away(&desired), Some("node-2".to_string()));
    assert_eq!(
        council_app_evidence(&desired, None, &Default::default())[0].volume_home_away,
        None
    );

    let mut back = live.clone();
    back.insert("node-2".to_string());
    assert_eq!(
        council_app_evidence(&desired, Some(&back), &Default::default())[0].volume_home_away,
        None
    );

    let mut stopped = desired.clone();
    stopped.stopped_apps.insert(db.clone());
    assert_eq!(away(&stopped), None);

    let mut retired = desired.clone();
    retired.security_state.crl.retired_nodes.insert(
        "node-2".into(),
        crate::cluster::retirement::NodeRetirement {
            node_id: "node-2".into(),
            retired_by: "operator".into(),
            reason: "disk died".into(),
            retired_at_unix_ms: 30,
            released_placements: Default::default(),
            released_registry_writers: Default::default(),
            released_node_fault: None,
            released_endpoint_consumer: false,
            held_copies_lost: Vec::new(),
        },
    );
    assert_eq!(away(&retired), None);
}

/// #482: desired-app evidence names every node holding an app's managed
/// volume, so a snapshot request can reach it from any node: the placements,
/// a stopped app's last homes, never a decommissioned node, and nothing for
/// an app without a managed volume.
#[test]
fn council_app_evidence_names_the_nodes_holding_an_apps_volume() {
    let mut desired = crate::council::types::DesiredState::default();
    let db = crate::meat::types::AppId::new("db", "prod");
    let web = crate::meat::types::AppId::new("web", "prod");
    let volume_spec: crate::config::app::AppSpec =
        toml::from_str("image = \"x:1\"\nreplicas = 2\n[[volumes]]\npath = \"/data\"\n").unwrap();
    let plain_spec: crate::config::app::AppSpec = toml::from_str(r#"image = "x:1""#).unwrap();
    desired.apps.insert(db.clone(), volume_spec);
    desired.apps.insert(web.clone(), plain_spec);
    let placement = |node: &str, ordinal| crate::meat::types::Placement {
        node_id: crate::meat::NodeId::new(node),
        resources: crate::meat::Resources::new(100, 0, 0),
        ordinal,
    };
    desired.scheduling.insert(
        db.clone(),
        vec![placement("node-3", 0), placement("node-1", 1)],
    );
    desired.scheduling.insert(web, vec![placement("node-2", 0)]);

    let homes = |desired: &crate::council::types::DesiredState| {
        council_app_evidence(desired, None, &Default::default())
            .into_iter()
            .map(|app| (app.app, app.volume_homes))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        homes(&desired),
        [
            (
                "db".to_string(),
                vec!["node-3".to_string(), "node-1".to_string()]
            ),
            ("web".to_string(), Vec::new()),
        ]
    );

    let mut stopped = desired.clone();
    stopped.stopped_apps.insert(db.clone());
    stopped.scheduling.insert(db.clone(), Vec::new());
    stopped
        .last_placed_nodes
        .insert(db.clone(), vec![crate::meat::NodeId::new("node-3")]);
    assert_eq!(homes(&stopped)[0].1, ["node-3".to_string()]);

    let mut retired = desired.clone();
    retired.security_state.crl.retired_nodes.insert(
        "node-3".into(),
        crate::cluster::retirement::NodeRetirement {
            node_id: "node-3".into(),
            retired_by: "operator".into(),
            reason: "disk died".into(),
            retired_at_unix_ms: 30,
            released_placements: Default::default(),
            released_registry_writers: Default::default(),
            released_node_fault: None,
            released_endpoint_consumer: false,
            held_copies_lost: Vec::new(),
        },
    );
    assert_eq!(homes(&retired)[0].1, ["node-1".to_string()]);
}

/// #3367 review: the leader names every node where a forced drain stopped a
/// replica that keeps its data in a managed volume there. Nothing else in
/// the row does: with another replica left, its homes are the others'.
#[test]
fn council_app_evidence_names_where_a_forced_drain_stopped_a_volume_app() {
    use crate::cluster::drain::{DrainOptions, DrainOwner, DrainRecord, forced_stops};
    let stopped_on = |spec: &str,
                      nodes: &[&str],
                      change: &dyn Fn(&mut crate::council::types::DesiredState)|
     -> Vec<String> {
        let mut desired = crate::council::types::DesiredState::default();
        let db = crate::meat::types::AppId::new("db", "prod");
        desired
            .apps
            .insert(db.clone(), toml::from_str(spec).unwrap());
        let mut placed: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(ordinal, node)| crate::meat::types::Placement {
                node_id: crate::meat::NodeId::new(*node),
                resources: crate::meat::Resources::new(100, 0, 0),
                ordinal: ordinal as u32,
            })
            .collect();
        desired.scheduling.insert(db.clone(), placed.clone());
        let stops = forced_stops(&desired, "node-1", DrainOptions::default());
        desired.drains.insert(
            "node-1".into(),
            DrainRecord {
                set_by: "alice".into(),
                owner: DrainOwner::Operator,
                started_at_unix_secs: 1,
                timeout_secs: 600,
                force: true,
                forced_stops: stops,
                move_volumes: false,
            },
        );
        placed.retain(|placement| placement.node_id.0 != "node-1");
        let last = if placed.is_empty() {
            vec![crate::meat::NodeId::new("node-1")]
        } else {
            placed.iter().map(|p| p.node_id.clone()).collect()
        };
        desired.last_placed_nodes.insert(db.clone(), last);
        desired.scheduling.insert(db, placed);
        change(&mut desired);
        let row =
            serde_json::to_value(&council_app_evidence(&desired, None, &Default::default())[0])
                .unwrap();
        serde_json::from_value(row["force_stopped_on"].clone()).unwrap_or_default()
    };
    let one = "image = \"x:1\"\n[[volumes]]\npath = \"/data\"\n";
    let two = "image = \"x:1\"\nreplicas = 2\n[[volumes]]\npath = \"/data\"\n";
    let nothing = |_: &mut crate::council::types::DesiredState| {};
    assert_eq!(stopped_on(one, &["node-1"], &nothing), ["node-1"]);
    assert_eq!(stopped_on(two, &["node-1", "node-2"], &nothing), ["node-1"]);

    // A host path is the operator's own directory, which no snapshot takes.
    let host = "image = \"x:1\"\n[[volumes]]\npath = \"/data\"\nsource = \"/srv/db\"\n";
    assert!(stopped_on(host, &["node-1"], &nothing).is_empty());
    // Uncordoned.
    assert!(stopped_on(one, &["node-1"], &|desired| desired.drains.clear()).is_empty());
    // The replica once moved from node-1 to node-3 and came back with no
    // move (node-3 was decommissioned, say), before this drain stopped it.
    // That move is over and says nothing about this stop.
    let moved_before = |desired: &mut crate::council::types::DesiredState| {
        let db = crate::meat::types::AppId::new("db", "prod");
        let record: crate::moves::MoveRecord = serde_json::from_value(serde_json::json!({
            "id": 1,
            "replica": {"app": db, "ordinal": 0},
            "source": "node-1",
            "target": "node-3",
            "mode": "cold",
            "epoch": 0,
            "spec_fingerprint": "",
            "phase": "completed",
            "carries_volumes": true,
            "requested_by": "alice",
            "cause": {"kind": "operator"},
            "requested_at_unix_ms": 1,
            "changed_at_unix_ms": 2,
        }))
        .unwrap();
        desired.moves.records.insert(record.id, record);
    };
    let named = stopped_on(two, &["node-1", "node-2"], &moved_before);
    assert_eq!(named, ["node-1"]);
}

/// #2835: `ledger` is pinned to node-3, which gossip calls dead. Its
/// replica may still run there, so the dashboard calls it unknown and
/// names the node it was last on, as the summary does, not down.
#[test]
fn dashboard_calls_an_app_on_an_unreachable_node_unknown() {
    let ledger = crate::bun::diagnostics::DesiredAppEvidence {
        drain_waiting: Vec::new(),
        force_stopped_on: Vec::new(),
        moving_copies: Vec::new(),
        owner: None,
        app: "ledger".into(),
        namespace: "default".into(),
        desired_replicas: 1,
        scheduled_replicas: 0,
        placements: std::collections::BTreeMap::from([("node-3".to_string(), 1)]),
        service_port: None,
        volume_held_on: Vec::new(),
        blocked: None,
        volume_home_away: None,
        volume_home_unheard: None,
        unschedulable: Some(crate::meat::types::Unschedulable {
            placed: 0,
            wanted: 1,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch,
        }),
        rollout_failed: None,
        rollout_waiting_on: Vec::new(),
        volume_homes: Vec::new(),
        managed_volumes: Vec::new(),
        stopped: false,
        cpu_autoscale: None,
        standby: None,
        last_rehearsal: None,
    };
    let unreachable =
        std::collections::BTreeMap::from([("node-3".to_string(), Some(1_800_000_000_000))]);
    let rows = statuses_to_dashboard_apps(&[], std::slice::from_ref(&ledger), &unreachable);
    assert_eq!(rows[0].state, "unknown");
    assert_eq!(
        rows[0].unseen,
        [crate::bun::summary::UnseenReplicas {
            node: "node-3".to_string(),
            replicas: 1,
            since_unix_ms: Some(1_800_000_000_000),
        }]
    );

    // Placed on a node that's alive and not running there, it's down.
    let rows = statuses_to_dashboard_apps(&[], &[ledger], &Default::default());
    assert_eq!(rows[0].state, "down");
    assert!(rows[0].unseen.is_empty());
}

#[test]
fn dashboard_states_come_from_the_shared_app_rollup() {
    let mut running: InstanceStatus = serde_json::from_value(serde_json::json!({
        "id":"web-0", "app_name":"web", "namespace":"default", "state":"ready",
        "restart_count":0,"host_port":null,"pid":null
    }))
    .unwrap();
    let mut failed = running.clone();
    failed.id = "web-1".into();
    failed.state = "failed".into();
    let desired = vec![
        crate::bun::diagnostics::DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            owner: None,
            app: "web".into(),
            namespace: "default".into(),
            desired_replicas: 3,
            scheduled_replicas: 2,
            placements: Default::default(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_away: None,
            volume_home_unheard: None,
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            volume_homes: Vec::new(),
            managed_volumes: Vec::new(),
            stopped: false,
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        },
        crate::bun::diagnostics::DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            owner: None,
            app: "pending".into(),
            namespace: "default".into(),
            desired_replicas: 2,
            scheduled_replicas: 0,
            placements: Default::default(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_away: None,
            volume_home_unheard: None,
            unschedulable: None,
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            volume_homes: Vec::new(),
            managed_volumes: Vec::new(),
            stopped: false,
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        },
    ];
    let rows = statuses_to_dashboard_apps(
        &[running.clone(), failed.clone()],
        &desired,
        &Default::default(),
    );
    let web = rows.iter().find(|row| row.name == "web").unwrap();
    assert_eq!((web.instances_running, web.instances_desired), (1, 3));
    assert_eq!(web.state, "degraded", "the word relish apps and status use");
    let pending = rows.iter().find(|row| row.name == "pending").unwrap();
    assert_eq!(
        (pending.instances_running, pending.instances_desired),
        (0, 2)
    );
    assert_eq!(pending.state, "down");

    // Every replica running reads `running`, even beside a failed extra.
    let mut second = running.clone();
    second.id = "web-2".into();
    let mut third = running.clone();
    third.id = "web-3".into();
    let rows = statuses_to_dashboard_apps(
        &[running.clone(), second, third, failed],
        &desired,
        &Default::default(),
    );
    assert_eq!(
        rows.iter().find(|row| row.name == "web").unwrap().state,
        "running"
    );

    // An app that wants no replicas is stopped.
    let mut stopped = desired.clone();
    stopped[1].desired_replicas = 0;
    let rows = statuses_to_dashboard_apps(&[running.clone()], &stopped, &Default::default());
    assert_eq!(
        rows.iter().find(|row| row.name == "pending").unwrap().state,
        "stopped"
    );

    // #326, #423: an app the quota or a missing volume home holds back is
    // `down` in the table, as in `relish apps`; its page says why.
    let mut quota_blocked = desired.clone();
    quota_blocked[1].blocked = Some(crate::meat::quota::QuotaError::MaxAppsExceeded {
        namespace: "default".into(),
        current: 1,
        limit: 1,
    });
    let rows = statuses_to_dashboard_apps(&[running.clone()], &quota_blocked, &Default::default());
    assert_eq!(
        rows.iter().find(|row| row.name == "pending").unwrap().state,
        "down"
    );

    running.state = "stopped".into();
    let rows = statuses_to_dashboard_apps(&[running], &desired, &Default::default());
    assert_eq!(
        rows.iter()
            .find(|row| row.name == "web")
            .unwrap()
            .instances_running,
        0
    );
}

#[tokio::test]
async fn status_returns_instances() {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());

    tokio::spawn(async move {
        agent.run().await;
    });

    let app = router(
        cmd_tx.clone(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );

    // Deploy first via channel
    let (event_tx, mut event_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config: crate::config::Config::parse(
                r#"
                    [app.web]
                    image = "myapp:v1"
                    port = 8080
                "#,
            )
            .unwrap(),
            events: event_tx,
        })
        .await
        .unwrap();
    while event_rx.recv().await.is_some() {}

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(!json.as_array().unwrap().is_empty());

    shutdown.cancel();
}

#[tokio::test]
async fn status_nonexistent_app_returns_404() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/status/nope/default")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    shutdown.cancel();
}

#[tokio::test]
async fn stop_nonexistent_app_returns_404() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/stop/nope/default")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    shutdown.cancel();
}

#[tokio::test]
async fn exec_nonexistent_app_returns_404() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/exec/nope/default")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"command":["echo","hi"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // A standalone node is the whole cluster, but it still says where it
    // looked rather than that the app doesn't exist (#2764).
    assert_eq!(
        body["error"],
        "no running instance of app \"nope\" in namespace \"default\" on this node"
    );
    shutdown.cancel();
}

/// Places `app` in the default namespace on `nodes`, ordinal by ordinal.
async fn place(council: &crate::council::CouncilNode, app: &str, nodes: &[&str]) {
    use crate::meat::{AppId, NodeId, Placement, Resources, SchedulingDecision};
    let decision = SchedulingDecision {
        app_id: AppId::new(app, "default"),
        placements: nodes
            .iter()
            .zip(0u32..)
            .map(|(node, ordinal)| Placement {
                node_id: NodeId::new(*node),
                resources: Resources::new(100, 64, 0),
                ordinal,
            })
            .collect(),
    };
    assert!(!matches!(
        write_admission_fixture(
            council,
            crate::council::RaftRequest::SchedulingDecision(decision)
        )
        .await
        .unwrap(),
        crate::council::CouncilResponse::Refused { .. }
    ));
}

/// The `error` a node's exec of `app` answers, which must be a 404.
async fn exec_refusal(node: &ConsoleNode, app: &str, body: &str) -> String {
    let (status, answer) = post_authenticated(
        node.app.clone(),
        &format!("/v1/exec/{app}/default"),
        &node.admin,
        body,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer:?}");
    let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
    answer["error"].as_str().unwrap().to_string()
}

/// #2764: a node runs an exec only in its own instances. Asked about an
/// app that runs elsewhere, it used to answer `app "api" not found in
/// namespace "default"`, which reads as if the cluster doesn't know the
/// app. It now names itself, and the nodes the cluster placed the app on,
/// from the desired state it already holds.
#[tokio::test]
async fn exec_in_an_app_placed_elsewhere_names_this_node_and_where_it_is() {
    let council = seeded_council("exec-elsewhere").await;
    place(&council, "api", &["node-3", "node-2"]).await;
    place(&council, "idle", &["node-1"]).await;
    for request in [
        crate::council::RaftRequest::AppSpec {
            app_id: crate::meat::AppId::new("paused", "default"),
            spec: Box::new(toml::from_str("image = \"t:v1\"").unwrap()),
        },
        crate::council::RaftRequest::AppStop {
            app_id: crate::meat::AppId::new("paused", "default"),
        },
    ] {
        assert!(!matches!(
            council.write(request).await.unwrap(),
            crate::council::CouncilResponse::Refused { .. }
        ));
    }
    let node = console_node_on(council, "node-1", 9117).await;

    assert_eq!(
        exec_refusal(&node, "api", r#"{"command":["true"]}"#).await,
        "no running instance of app \"api\" in namespace \"default\" on node \"node-1\"; \
         it's placed on node-2 and node-3 (relish exec finds the node for you)"
    );
    // A named instance narrows it to the node its ordinal is placed on.
    assert_eq!(
        exec_refusal(
            &node,
            "api",
            r#"{"command":["true"],"instance":"default__api-1"}"#
        )
        .await,
        "no running instance \"default__api-1\" of app \"api\" in namespace \"default\" \
         on node \"node-1\"; it's placed on node-2 (relish exec finds the node for you)"
    );
    // Placed here, but not running: the answer is the app's state.
    assert_eq!(
        exec_refusal(&node, "idle", r#"{"command":["true"]}"#).await,
        "no running instance of app \"idle\" in namespace \"default\" on node \"node-1\"; \
         it's placed on this node but isn't running (relish status shows why)"
    );
    // Stopped with `relish stop`: placed nowhere, on purpose.
    assert_eq!(
        exec_refusal(&node, "paused", r#"{"command":["true"]}"#).await,
        "no running instance of app \"paused\" in namespace \"default\" on node \"node-1\"; \
         it's stopped (relish apply starts it again)"
    );
    // Nothing placed anywhere: the node says only what it knows.
    assert_eq!(
        exec_refusal(&node, "ghost", r#"{"command":["true"]}"#).await,
        "no running instance of app \"ghost\" in namespace \"default\" on node \"node-1\""
    );
}

/// An exec router whose agent answers each exec with the next of `answers`.
fn exec_answering_router(
    answers: Vec<Result<crate::grill::ExecOutput, crate::bun::BunError>>,
) -> Router {
    let (tx, mut rx) = mpsc::channel(4);
    tokio::spawn(async move {
        let mut answers = answers.into_iter();
        while let Some(command) = rx.recv().await {
            if let AgentCommand::Exec { response, .. } = command
                && let Some(answer) = answers.next()
            {
                let _ = response.send(answer);
            }
        }
    });
    router(
        tx, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    )
}

async fn post_exec(app: &Router) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/exec/web/default")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"command":["false"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

/// D34: a command that ran and exited non-zero answers 200 with its exit
/// code; only a failure to run it is an HTTP error, and each keeps its own
/// status instead of all becoming 404.
#[tokio::test]
async fn exec_answers_with_the_exit_code_and_distinct_failure_statuses() {
    let app = exec_answering_router(vec![
        Ok(crate::grill::ExecOutput {
            output: "boom\n".into(),
            exit_code: 3,
            start_failure: None,
        }),
        Err(crate::bun::BunError::ExecTimeout {
            app_name: "web".into(),
            namespace: "default".into(),
            seconds: 300,
        }),
        Err(crate::bun::BunError::AppNotFound {
            app_name: "web".into(),
            namespace: "default".into(),
        }),
    ]);
    let (status, body) = post_exec(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["exit_code"], 3);
    assert_eq!(body["output"], "boom\n");
    let (status, _) = post_exec(&app).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    let (status, _) = post_exec(&app).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// #2128: the request's `timeout_seconds` reaches the agent, held to the
/// cap, and a request without one gets the cap.
#[tokio::test]
async fn exec_passes_the_requested_timeout_to_the_agent_capped() {
    let (tx, mut rx) = mpsc::channel(4);
    let seen = tokio::spawn(async move {
        let mut timeouts = Vec::new();
        while let Some(command) = rx.recv().await {
            if let AgentCommand::Exec {
                timeout, response, ..
            } = command
            {
                timeouts.push(timeout);
                let _ = response.send(Ok(crate::grill::ExecOutput {
                    output: String::new(),
                    exit_code: 0,
                    start_failure: None,
                }));
                if timeouts.len() == 3 {
                    break;
                }
            }
        }
        timeouts
    });
    let app = router(
        tx, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    );
    for body in [
        r#"{"command":["true"],"timeout_seconds":60}"#,
        r#"{"command":["true"],"timeout_seconds":100000}"#,
        r#"{"command":["true"]}"#,
    ] {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/exec/web/default")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{body}");
    }
    let cap = crate::bun::agent::MAX_EXEC_TIMEOUT;
    assert_eq!(
        seen.await.unwrap(),
        vec![std::time::Duration::from_secs(60), cap, cap]
    );
}

#[tokio::test]
async fn nodes_endpoint_advertises_only_resolved_peer_api_addresses() {
    let (tx, mut rx) = mpsc::channel(1);
    let worker = tokio::spawn(async move {
        let Some(AgentCommand::Nodes { response, .. }) = rx.recv().await else {
            panic!("expected membership request");
        };
        response
            .send(
                ["one", "guessed", "unknown"]
                    .into_iter()
                    .map(|id| super::super::agent::NodeStatus {
                        unreachable_since_unix_ms: None,
                        labels_unheard: false,
                        node_id: id.to_string(),
                        address: "127.0.0.1:7946".to_string(),
                        api_address: None,
                        state: "alive".to_string(),
                        incarnation: 1,
                        is_council: true,
                        is_leader: false,
                        labels: Default::default(),
                    })
                    .collect(),
            )
            .unwrap();
    });
    let membership = Arc::new(RwLock::new(vec![
        NodeMembershipInfo {
            node_id: crate::meat::NodeId::new("one"),
            address: "[::1]:19117".parse().unwrap(),
            api_advertised: true,
            jobs: None,
        },
        // Known to gossip, but its own directory extension hasn't
        // arrived: the address is only a port-offset guess.
        NodeMembershipInfo {
            node_id: crate::meat::NodeId::new("guessed"),
            address: "[::1]:19999".parse().unwrap(),
            api_advertised: false,
            jobs: None,
        },
    ]));
    let app = router(
        tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(membership),
        None,
        9117,
        None,
    );
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/cluster/nodes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let nodes: Vec<crate::bun::agent::NodeStatus> = serde_json::from_slice(&body).unwrap();
    assert_eq!(nodes[0].api_address, Some("[::1]:19117".parse().unwrap()));
    // A guess is not evidence: clients building an upgrade plan would
    // hand it back as the node's address and be refused.
    assert_eq!(nodes[1].api_address, None);
    assert_eq!(nodes[2].api_address, None);
    worker.await.unwrap();
}

/// Gossip's live view drops a dead member; the listing hands the agent
/// the ones this node remembers, so `relish nodes` shows them as dead, or
/// as left when they shut down cleanly.
#[tokio::test]
async fn nodes_endpoint_lists_remembered_dead_members_as_dead() {
    let (tx, mut rx) = mpsc::channel(1);
    let worker = tokio::spawn(async move {
        let Some(AgentCommand::Nodes { down, response }) = rx.recv().await else {
            panic!("expected membership request");
        };
        // The agent lists them after its live members; echo them back.
        response.send(down).unwrap();
    });
    let known = KnownMembers::default();
    let member = |name: &str, port: u16, state| RosterMember {
        info: NodeMembershipInfo {
            node_id: crate::meat::NodeId::new(name),
            address: std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            api_advertised: true,
            jobs: None,
        },
        gossip_address: std::net::SocketAddr::from(([127, 0, 0, 1], port - 3)),
        state,
        incarnation: 4,
        labels: std::collections::BTreeMap::from([("zone".to_string(), "a".to_string())]).into(),
    };
    use crate::mustard::state::NodeState::{Alive, Dead, Left, Suspect};
    known
        .refresh(
            vec![
                member("one", 19117, Alive),
                member("doubtful", 19217, Suspect),
                member("dead", 19317, Dead),
                // Shut down cleanly: a reboot, so still listed (#2164).
                member("rebooting", 19417, Left),
            ],
            &Default::default(),
            std::time::Instant::now(),
        )
        .await;
    let app = router(
        tx, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    )
    .layer(axum::Extension(known));
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/cluster/nodes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let nodes: Vec<crate::bun::agent::NodeStatus> = serde_json::from_slice(&body).unwrap();
    assert_eq!(nodes.len(), 2, "{nodes:?}");
    assert_eq!(nodes[1].node_id, "rebooting");
    assert_eq!(nodes[1].state, "left");
    assert_eq!(nodes[0].node_id, "dead");
    assert_eq!(nodes[0].state, "dead");
    assert_eq!(nodes[0].address, "127.0.0.1:19314");
    assert_eq!(
        nodes[0].api_address,
        Some("127.0.0.1:19317".parse().unwrap())
    );
    assert_eq!(nodes[0].incarnation, 4);
    assert_eq!(nodes[0].labels["zone"], "a");
    worker.await.unwrap();
}

#[tokio::test]
async fn version_endpoint_reports_the_build_commit() {
    let (app, shutdown) = test_setup();
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["commit"].as_str(),
        crate::upgrade::version::build_commit()
    );
    assert!(json.get("commit").is_some(), "the field is always present");
    assert_eq!(
        json["version"],
        crate::upgrade::version::compiled_version().to_string()
    );
    // relish picks each node's release artefact by this, not by its own host.
    assert_eq!(json["platform"], crate::upgrade::metadata::platform_key());
    // The test node runs no runc.
    assert!(json.get("runc_version").is_none(), "{json}");
    shutdown.cancel();
}

/// #2897: a runc node says which runc it runs, so `relish wtf` can name one
/// that misses a fast exec's exit.
#[tokio::test]
async fn version_endpoint_reports_the_runc_a_runc_node_runs() {
    async fn version_with(runtime: &str) -> serde_json::Value {
        let capabilities = crate::bun::capabilities::StaticCapabilities {
            container_runtime: runtime.to_string(),
            runtime_version: Some("runc version 1.3.4".to_string()),
            ..Default::default()
        };
        let (app, shutdown) = setup_with_auth_readiness_and_leases(
            Vec::new(),
            None,
            crate::bun::readiness::ReadinessTracker::new(),
            capabilities,
            None,
        )
        .await;
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        shutdown.cancel();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }
    assert_eq!(
        version_with("runc").await["runc_version"],
        "runc version 1.3.4"
    );
    assert_eq!(
        version_with("runc+process").await["runc_version"],
        "runc version 1.3.4"
    );
    // Another runtime's version line isn't runc's.
    assert!(version_with("apple").await.get("runc_version").is_none());
}

#[tokio::test]
async fn nodes_endpoint_returns_empty_list() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/cluster/nodes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    assert!(json.is_empty());
    shutdown.cancel();
}

#[tokio::test]
async fn council_endpoint_returns_default_status() {
    let (app, shutdown) = test_setup();

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/cluster/council")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["term"], 0);
    assert!(json["leader"].is_null());
    assert_eq!(json["app_count"], 0);
    assert!(json["members"].as_array().unwrap().is_empty());
    shutdown.cancel();
}

#[tokio::test]
async fn join_endpoint_returns_error_without_council() {
    let (app, shutdown) = test_setup();

    let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/cluster/join")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"compatibility": crate::compatibility::CURRENT, "token": "abc123", "node_id": "node-02", "csr_b64": ""}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

    // Without a council, join validation fails with a 400
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    shutdown.cancel();
}

#[tokio::test]
async fn incompatible_join_is_refused_before_csr_or_token_validation() {
    let (app, shutdown) = test_setup();
    let response = app.oneshot(axum::http::Request::builder()
            .method("POST").uri("/v1/cluster/join")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"compatibility":{"protocol":1,"state":1},"token":"unused","node_id":"old","csr_b64":"invalid!"}"#)).unwrap())
            .await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    shutdown.cancel();
}

#[tokio::test]
async fn join_route_is_reachable_without_a_bearer_token() {
    // The join route is public: a joiner has no bearer token yet, only a
    // join token in the body. It must not 401 — it reaches the handler
    // (and here fails validation at 400 because there is no council).
    let (app, shutdown) = test_setup();

    let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/cluster/join")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"compatibility": crate::compatibility::CURRENT, "token": "whatever", "node_id": "node-09", "csr_b64": ""}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    shutdown.cancel();
}

// --- UI auth (sessions + route lockdown) ---

/// A router whose token store holds one user token of the given role.
/// Returns the router, its shutdown handle, and the plaintext token.
fn ui_setup(role: crate::sesame::types::ApiRole) -> (Router, CancellationToken, String) {
    let (app, shutdown, plaintext, _store) = ui_setup_with_store(role, None);
    (app, shutdown, plaintext)
}

/// Like `ui_setup`, but the token can expire and the caller keeps the
/// token store, so a test can revoke or reissue tokens after logging in.
fn ui_setup_with_store(
    role: crate::sesame::types::ApiRole,
    expires_at: Option<std::time::SystemTime>,
) -> (
    Router,
    CancellationToken,
    String,
    crate::sesame::auth::TokenStore,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(31000, 32000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });

    let created = crate::sesame::token::create_token(
        "dash",
        role,
        crate::sesame::types::TokenScope::default(),
        expires_at,
    )
    .unwrap();
    let plaintext = created.plaintext.clone();
    let store = crate::sesame::auth::new_token_store();
    // `store` starts non-empty so the bootstrap-open window is closed.
    store.try_write().unwrap().push(created.token);

    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(store.clone()),
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    (app, shutdown, plaintext, store)
}

async fn ui_get(app: &Router, uri: &str, headers: &[(&str, &str)]) -> Response {
    let mut req = axum::http::Request::builder().method("GET").uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// POST a token to /ui/session and return the `rb_session` id from the
/// Set-Cookie header.
async fn login(app: &Router, token: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/ui/session")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={token}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "login should redirect"
    );
    let cookie = resp
        .headers()
        .get("set-cookie")
        .expect("session cookie set")
        .to_str()
        .unwrap();
    assert!(
        cookie.contains("HttpOnly"),
        "cookie must be HttpOnly: {cookie}"
    );
    assert!(
        cookie.contains("SameSite=Strict"),
        "cookie must be SameSite=Strict"
    );
    crate::sesame::session::session_id_from_cookie_header(cookie)
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn dashboard_requires_auth_once_user_tokens_exist() {
    let (app, shutdown, _t) = ui_setup(crate::sesame::types::ApiRole::ReadOnly);
    // A browser navigation with no cookie is redirected to the login page.
    let resp = ui_get(&app, "/", &[("accept", "text/html")]).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers().get("location").unwrap(), "/ui/login");
    shutdown.cancel();
}

#[tokio::test]
async fn dashboard_stays_open_during_the_bootstrap_window() {
    // test_setup has an empty token store → bootstrap-open.
    let (app, shutdown) = test_setup();
    let resp = ui_get(&app, "/", &[("accept", "text/html")]).await;
    assert_eq!(resp.status(), StatusCode::OK);
    shutdown.cancel();
}

#[tokio::test]
async fn a_session_cookie_grants_read_only_access_to_fragments() {
    let (app, shutdown, token) = ui_setup(crate::sesame::types::ApiRole::ReadOnly);
    let id = login(&app, &token).await;
    let cookie = format!("rb_session={id}");
    let resp = ui_get(&app, "/ui/fragment/apps", &[("cookie", &cookie)]).await;
    assert_eq!(resp.status(), StatusCode::OK);
    shutdown.cancel();
}

#[tokio::test]
async fn a_session_cookie_never_grants_write_access_even_for_an_admin_token() {
    // Even an Admin token, exchanged for a session, only reads: the session
    // context is always ReadOnly, so a write endpoint is forbidden.
    let (app, shutdown, token) = ui_setup(crate::sesame::types::ApiRole::Admin);
    let id = login(&app, &token).await;
    let cookie = format!("rb_session={id}");
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/apply")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn an_invalid_token_is_refused_at_the_session_route() {
    let (app, shutdown, _t) = ui_setup(crate::sesame::types::ApiRole::ReadOnly);
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/ui/session")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("token=rbrg_nope"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    shutdown.cancel();
}

/// Build a POST /ui/session request carrying `token`.
fn login_request(token: &str) -> axum::http::Request<Body> {
    axum::http::Request::builder()
        .method("POST")
        .uri("/ui/session")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("token={token}")))
        .unwrap()
}

#[tokio::test]
async fn a_malformed_login_is_refused_promptly() {
    // A junk token is refused by the shape check alone, before any hashing
    // (B12).
    let (app, shutdown, _t) = ui_setup(crate::sesame::types::ApiRole::ReadOnly);
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        app.clone().oneshot(login_request("nope")),
    )
    .await
    .expect("a malformed login must be refused promptly")
    .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    shutdown.cancel();
}

#[tokio::test]
async fn a_dashboard_session_ends_when_its_token_is_revoked() {
    // B11: the cookie is only as good as the token it was exchanged for.
    // A second token keeps the store non-empty, so auth stays enforced.
    let (app, shutdown, token, store) =
        ui_setup_with_store(crate::sesame::types::ApiRole::ReadOnly, None);
    let spare = crate::sesame::token::create_token(
        "spare",
        crate::sesame::types::ApiRole::Admin,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    store.write().await.push(spare.token);
    let id = login(&app, &token).await;
    let cookie = format!("rb_session={id}");
    let before = ui_get(&app, "/ui/fragment/apps", &[("cookie", &cookie)]).await;
    assert_eq!(before.status(), StatusCode::OK);

    store.write().await.retain(|t| t.name != "dash");
    let after = ui_get(&app, "/ui/fragment/apps", &[("cookie", &cookie)]).await;
    assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
    shutdown.cancel();
}

#[tokio::test]
async fn the_session_cookie_expires_no_later_than_its_token() {
    let expiry = std::time::SystemTime::now() + std::time::Duration::from_secs(600);
    let (app, shutdown, token, _store) =
        ui_setup_with_store(crate::sesame::types::ApiRole::ReadOnly, Some(expiry));
    let resp = app.clone().oneshot(login_request(&token)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let cookie = resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    let max_age: u64 = cookie
        .split("; ")
        .find_map(|part| part.strip_prefix("Max-Age="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(max_age <= 600, "cookie outlives its token: {cookie}");
    assert!(max_age > 500, "cookie cut unexpectedly short: {cookie}");
    shutdown.cancel();
}

#[tokio::test]
async fn static_assets_and_health_stay_public() {
    let (app, shutdown, _t) = ui_setup(crate::sesame::types::ApiRole::ReadOnly);
    // Health needs no cookie even with tokens configured.
    let health = ui_get(&app, "/v1/health", &[]).await;
    assert_eq!(health.status(), StatusCode::OK);
    // The login page itself must be reachable while logged out.
    let login_page = ui_get(&app, "/ui/login", &[("accept", "text/html")]).await;
    assert_eq!(login_page.status(), StatusCode::OK);
    shutdown.cancel();
}

// --- GitOps webhook (GIT3) ---------------------------------------------

/// A router whose GitOps webhook route is wired to a validator with the
/// given secret. Returns the app plus the receiver, so a test observes a
/// triggered sync by a real message on the channel rather than a sleep.
fn webhook_setup(secret: &str, rate_limit: u32) -> (Router, mpsc::Receiver<()>, CancellationToken) {
    webhook_setup_for_council(secret, rate_limit, None)
}

fn webhook_setup_for_council(
    secret: &str,
    rate_limit: u32,
    council: Option<Arc<crate::council::CouncilNode>>,
) -> (Router, mpsc::Receiver<()>, CancellationToken) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });

    let (webhook_tx, webhook_rx) = mpsc::channel::<()>(4);
    let validator = Arc::new(tokio::sync::Mutex::new(
        crate::lettuce::webhook::WebhookValidator::new(secret, rate_limit),
    ));
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        council,
        None,
        None,
        None,
        None,
        Some(webhook_tx),
        Some(validator),
        9117,
        None,
        None,
        None,
        "default".to_string(),
        None,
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
    (app, webhook_rx, shutdown)
}

fn github_signature(secret: &str, body: &[u8]) -> String {
    use ring::hmac;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, body);
    format!("sha256={}", hex::encode(tag.as_ref()))
}

async fn post_webhook(app: &Router, body: &[u8], headers: &[(&str, String)]) -> StatusCode {
    let mut req = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/gitops/webhook");
    for (name, value) in headers {
        req = req.header(*name, value);
    }
    app.clone()
        .oneshot(req.body(Body::from(body.to_vec())).unwrap())
        .await
        .unwrap()
        .status()
}

async fn post_authenticated(
    app: Router,
    uri: &str,
    bearer: &str,
    body: &str,
    lease_id: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"));
    if uri != "/v1/apply" {
        request = request.header("content-type", "application/json");
    }
    if let Some(lease_id) = lease_id {
        request = request.header("x-reliaburger-test-lease", lease_id);
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

async fn post_capacity_apply(
    app: Router,
    bearer: &str,
    lease_id: &str,
    namespace: &str,
) -> (StatusCode, Vec<u8>) {
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/apply")
                .header("authorization", format!("Bearer {bearer}"))
                .header("x-reliaburger-test-lease", lease_id)
                .header("x-reliaburger-capacity-probe", "acknowledged")
                .body(Body::from(format!(
                    "[app.capacity]\nimage = \"test:v1\"\nnamespace = \"{namespace}\"\n"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

async fn get_authenticated(app: Router, uri: &str, bearer: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

async fn delete_authenticated(app: Router, uri: &str, bearer: &str) -> StatusCode {
    app.oneshot(
        axum::http::Request::builder()
            .method("DELETE")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
    .status()
}

#[tokio::test]
async fn webhook_rejects_a_bad_signature_without_triggering_a_sync() {
    let secret = "hooksecret";
    let (app, mut rx, shutdown) = webhook_setup(secret, 10);
    let body = br#"{"after":"abc"}"#;

    let status = post_webhook(
        &app,
        body,
        &[("x-hub-signature-256", "sha256=deadbeef".to_string())],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // No sync was triggered.
    assert!(rx.try_recv().is_err(), "a bad signature must not sync");
    shutdown.cancel();
}

#[tokio::test]
async fn webhook_full_queue_is_bounded_and_delivery_can_be_retried() {
    let (app, mut receiver, shutdown) = webhook_setup("hooksecret", 100);
    // Each delivery is a distinct push: a repeated body is a replay (#2408).
    let body = |id: usize| format!(r#"{{"after":"abc{id}"}}"#).into_bytes();
    let headers = |id: usize| {
        vec![
            (
                "x-hub-signature-256",
                github_signature("hooksecret", &body(id)),
            ),
            ("x-github-delivery", format!("queue-{id}")),
        ]
    };
    for id in 0..4 {
        assert_eq!(
            post_webhook(&app, &body(id), &headers(id)).await,
            StatusCode::ACCEPTED
        );
    }
    // A full queue that blocked would never answer: the bound only catches
    // that hang (#2955).
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        post_webhook(&app, &body(4), &headers(4)),
    )
    .await
    .expect("full queue must not stall the request");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    receiver.recv().await.unwrap();
    assert_eq!(
        post_webhook(&app, &body(4), &headers(4)).await,
        StatusCode::ACCEPTED
    );
    shutdown.cancel();
}

#[tokio::test]
async fn webhook_refuses_a_closed_sync_loop() {
    let (app, receiver, shutdown) = webhook_setup("hooksecret", 10);
    drop(receiver);
    let body = br#"{"after":"abc123","ref":"refs/heads/main"}"#;
    let status = post_webhook(
        &app,
        body,
        &[
            ("x-hub-signature-256", github_signature("hooksecret", body)),
            ("x-github-delivery", "closed-loop".into()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    shutdown.cancel();
}

#[tokio::test]
async fn webhook_rejects_a_missing_signature() {
    let (app, mut rx, shutdown) = webhook_setup("hooksecret", 10);
    let status = post_webhook(&app, br#"{}"#, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(rx.try_recv().is_err());
    shutdown.cancel();
}

#[tokio::test]
async fn a_valid_github_signed_webhook_triggers_a_sync_without_a_bearer_token() {
    let secret = "hooksecret";
    let (app, mut rx, shutdown) = webhook_setup(secret, 10);
    let body = br#"{"after":"abc123","ref":"refs/heads/main"}"#;
    let sig = github_signature(secret, body);

    // No Authorization header at all — the provider never sends one.
    let status = post_webhook(
        &app,
        body,
        &[
            ("x-hub-signature-256", sig),
            ("x-github-delivery", "delivery-1".to_string()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // Observable: the sync loop was nudged.
    assert!(
        rx.recv().await.is_some(),
        "a valid webhook must trigger a sync"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn webhook_rejects_a_replayed_delivery_id() {
    let secret = "hooksecret";
    let (app, mut rx, shutdown) = webhook_setup(secret, 10);
    let body = br#"{"after":"abc"}"#;
    let sig = github_signature(secret, body);
    let headers = [
        ("x-hub-signature-256", sig),
        ("x-github-delivery", "same-id".to_string()),
    ];

    assert_eq!(
        post_webhook(&app, body, &headers).await,
        StatusCode::ACCEPTED
    );
    assert!(rx.recv().await.is_some());
    // The same delivery id a second time is a replay.
    assert_eq!(
        post_webhook(&app, body, &headers).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(rx.try_recv().is_err(), "a replay must not sync again");
    shutdown.cancel();
}

#[tokio::test]
async fn webhook_rate_limit_trips_on_a_flood() {
    let secret = "hooksecret";
    // One trigger per minute.
    let (app, _rx, shutdown) = webhook_setup(secret, 1);
    let body = br#"{"after":"abc"}"#;
    let sig = github_signature(secret, body);

    // First unique delivery is accepted.
    assert_eq!(
        post_webhook(
            &app,
            body,
            &[
                ("x-hub-signature-256", sig.clone()),
                ("x-github-delivery", "d-1".to_string())
            ]
        )
        .await,
        StatusCode::ACCEPTED
    );
    // Second, a new push with a fresh delivery id, but the per-minute
    // slot is used → 429.
    let second = br#"{"after":"def"}"#;
    assert_eq!(
        post_webhook(
            &app,
            second,
            &[
                ("x-hub-signature-256", github_signature(secret, second)),
                ("x-github-delivery", "d-2".to_string())
            ]
        )
        .await,
        StatusCode::TOO_MANY_REQUESTS
    );
    shutdown.cancel();
}

#[tokio::test]
async fn webhook_fails_closed_without_a_configured_secret() {
    // A webhook tx but no validator (no `[gitops] webhook_secret`): the
    // route must refuse rather than trigger unauthenticated syncs.
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });
    let (webhook_tx, mut rx) = mpsc::channel::<()>(4);
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(webhook_tx),
        None,
        9117,
        None,
        None,
        None,
        "default".to_string(),
        None,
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
    let status = post_webhook(&app, br#"{}"#, &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn app_metrics_name_injection_cannot_bypass_predicate() {
    // OBS1-remainder: `metrics_app_handler` interpolated `?name=` and the
    // `namespace/app` path into SQL raw. A crafted name like `x' OR '1'='1`
    // must be matched literally (finding nothing), not executed as SQL that
    // drops the WHERE predicate and leaks another app's rows.
    let (app, shutdown, _dir) = test_setup_with_metrics(&[
        ("cpu", "default/web", 1.0),
        ("secret_metric", "default/web", 99.0),
    ])
    .await;

    // Injection in the metric name.
    let injected = "x%27%20OR%20%271%27%3D%271"; // x' OR '1'='1
    let uri = format!("/v1/metrics/app/web/default?name={injected}");
    let (status, body) = get(app, &uri).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    assert!(
        parsed.data.is_empty(),
        "injection leaked rows: {:?}",
        parsed.data
    );

    // The benign path still returns the one matching row.
    let (app, shutdown2, _dir2) = test_setup_with_metrics(&[
        ("cpu", "default/web", 1.0),
        ("secret_metric", "default/web", 99.0),
    ])
    .await;
    let (status, body) = get(app, "/v1/metrics/app/web/default?name=secret_metric").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.data.len(), 1);
    assert_eq!(parsed.data[0].value, 99.0);

    shutdown.cancel();
    shutdown2.cancel();
}

/// With no `start`, the per-app endpoint reads the last fifteen minutes
/// rather than the whole retention period.
#[tokio::test]
async fn app_metrics_default_to_the_recent_window() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let (app, shutdown, _dir) = test_setup_with_timed_metrics(&[
        ("requests_total", "default/web", "web-0", now - 3600, 1.0),
        ("requests_total", "default/web", "web-0", now - 30, 2.0),
    ])
    .await;
    let (status, body) = get(app.clone(), "/v1/metrics/app/web/default").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.data.len(), 1, "{:?}", parsed.data);
    assert_eq!(parsed.data[0].value, 2.0);

    // An explicit start still reaches back.
    let (_, body) = get(
        app,
        &format!("/v1/metrics/app/web/default?start={}", now - 7200),
    )
    .await;
    let parsed: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.data.len(), 2);
    shutdown.cancel();
}

#[tokio::test]
async fn app_metrics_per_series_returns_only_the_latest_samples() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let (app, shutdown, _dir) = test_setup_with_timed_metrics(&[
        ("requests_total", "default/web", "web-0", now - 30, 1.0),
        ("requests_total", "default/web", "web-0", now - 20, 2.0),
        ("requests_total", "default/web", "web-0", now - 10, 3.0),
        ("up", "default/web", "web-0", now - 10, 1.0),
    ])
    .await;
    let (status, body) = get(app, "/v1/metrics/app/web/default?per_series=1").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    let mut latest: Vec<(String, f64)> = parsed
        .data
        .iter()
        .map(|row| (row.metric_name.clone(), row.value))
        .collect();
    latest.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        latest,
        vec![("requests_total".to_string(), 3.0), ("up".to_string(), 1.0)]
    );
    shutdown.cancel();
}

/// The dashboard's chart script reads `{timestamps, series: [{label,
/// values}]}` with one series per instance and `values` aligned to
/// `timestamps` (brioche.js `toChart`). Counters arrive as rates.
#[tokio::test]
async fn the_chart_endpoint_answers_one_rate_line_per_instance() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let (app, shutdown, _dir) = test_setup_with_timed_metrics(&[
        (
            "http_requests_total",
            "default/web",
            "web-0",
            now - 20,
            100.0,
        ),
        (
            "http_requests_total",
            "default/web",
            "web-0",
            now - 10,
            150.0,
        ),
        (
            "http_requests_total",
            "default/web",
            "web-1",
            now - 18,
            10.0,
        ),
        ("http_requests_total", "default/web", "web-1", now - 8, 30.0),
        (
            "http_requests_total",
            "default/other",
            "other-0",
            now - 8,
            999.0,
        ),
    ])
    .await;
    let (status, body) = get(
        app,
        "/v1/metrics/app/web/default/chart?name=http_requests_total&kind=rate",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let chart: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        chart["timestamps"],
        serde_json::json!([now - 10, now - 8]),
        "{chart}"
    );
    assert_eq!(
        chart["series"],
        serde_json::json!([
            {"label": "web-0", "values": [5.0, null]},
            {"label": "web-1", "values": [null, 2.0]},
        ]),
        "{chart}"
    );
    assert_eq!(chart["warnings"], serde_json::json!([]));
    shutdown.cancel();
}

#[tokio::test]
async fn the_chart_endpoint_draws_a_histogram_as_mean_latency() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let (app, shutdown, _dir) = test_setup_with_timed_metrics(&[
        ("latency_seconds_sum", "default/web", "web-0", now - 20, 1.0),
        ("latency_seconds_sum", "default/web", "web-0", now - 10, 3.0),
        (
            "latency_seconds_count",
            "default/web",
            "web-0",
            now - 20,
            10.0,
        ),
        (
            "latency_seconds_count",
            "default/web",
            "web-0",
            now - 10,
            50.0,
        ),
    ])
    .await;
    let (status, body) = get(
        app,
        "/v1/metrics/app/web/default/chart?name=latency_seconds&kind=mean",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let chart: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(chart["timestamps"], serde_json::json!([now - 10]));
    assert_eq!(chart["series"][0]["values"], serde_json::json!([0.05]));
    shutdown.cancel();
}

/// #2848: a histogram's p99 per scrape interval, from its stored buckets.
/// 100 requests in the interval: 90 within 100 ms, 99 within 500 ms, so
/// rank 99 lands at the top of the 500 ms bucket. A `q` outside 0 to 1, or
/// none, is a bad request.
#[tokio::test]
async fn the_chart_endpoint_draws_a_histogram_quantile_from_its_buckets() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let mut samples: Vec<LabelledSample<'_>> = Vec::new();
    for (le, before, after) in [
        (&[("le", "0.1")][..], 10.0, 100.0),
        (&[("le", "0.5")][..], 10.0, 109.0),
        (&[("le", "+Inf")][..], 10.0, 110.0),
    ] {
        samples.push((
            "latency_seconds_bucket",
            "default/web",
            "web-0",
            le,
            now - 20,
            before,
        ));
        samples.push((
            "latency_seconds_bucket",
            "default/web",
            "web-0",
            le,
            now - 10,
            after,
        ));
    }
    let (app, shutdown, _dir) = test_setup_with_labelled_metrics(&samples).await;
    let (status, body) = get(
        app.clone(),
        "/v1/metrics/app/web/default/chart?name=latency_seconds&kind=quantile&q=0.99",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let chart: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        chart["timestamps"],
        serde_json::json!([now - 10]),
        "{chart}"
    );
    assert_eq!(chart["series"][0]["label"], "web-0");
    assert_eq!(chart["series"][0]["values"], serde_json::json!([0.5]));

    let (status, body) = get(
        app.clone(),
        "/v1/metrics/app/web/default/chart?name=latency_seconds&kind=quantile&q=0.5",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let chart: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let p50 = chart["series"][0]["values"][0].as_f64().unwrap();
    assert!((p50 - 0.1 * 50.0 / 90.0).abs() < 1e-12, "{chart}");

    for query in ["kind=quantile", "kind=quantile&q=99", "kind=quantile&q=-1"] {
        let (status, _) = get(
            app.clone(),
            &format!("/v1/metrics/app/web/default/chart?name=latency_seconds&{query}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
    shutdown.cancel();
}

/// #3369: `/v1/diagnostics` leaves out the stored throttling counters of
/// an app with no instance on the node, so `relish wtf` doesn't keep
/// naming an app after it's deleted.
#[tokio::test]
async fn diagnostics_leave_out_the_throttling_of_a_deleted_app() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let mut samples: Vec<LabelledSample<'_>> = Vec::new();
    for (name, at, value) in [
        ("process_cpu_periods_total", now - 70, 1000.0),
        ("process_cpu_periods_total", now - 10, 1600.0),
        ("process_cpu_throttled_periods_total", now - 70, 100.0),
        ("process_cpu_throttled_periods_total", now - 10, 700.0),
    ] {
        samples.push((
            name,
            "default/ex-ledger",
            "ex-ledger-0",
            &[("namespace", "default")][..],
            at,
            value,
        ));
    }
    let (app, shutdown, _dir) = test_setup_with_labelled_metrics(&samples).await;
    let (status, body) = get(app, "/v1/diagnostics").await;
    assert_eq!(status, StatusCode::OK);
    let snapshot: crate::bun::diagnostics::LocalDiagnosticSnapshot =
        serde_json::from_slice(&body).unwrap();
    let throttling = snapshot
        .cpu_throttling
        .value()
        .expect("throttling is available");
    assert!(throttling.is_empty(), "{throttling:?}");
    shutdown.cancel();
}

/// #2849: `/v1/diagnostics` sends each instance's latency histogram
/// minute by minute, the app's latency histogram only, with its bounds as
/// `le` labels (JSON has no infinity), for `relish wtf`'s knee finding.
#[tokio::test]
async fn diagnostics_carry_each_instances_latency_minutes() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let mut samples: Vec<LabelledSample<'_>> = Vec::new();
    for (labels, before, after) in [
        (&[("namespace", "default"), ("le", "0.1")][..], 10.0, 90.0),
        (&[("namespace", "default"), ("le", "+Inf")][..], 10.0, 110.0),
    ] {
        for (name, at, value) in [
            ("http_request_duration_seconds_bucket", now - 70, before),
            ("http_request_duration_seconds_bucket", now - 10, after),
            // A histogram that isn't latency stays out.
            ("payload_bytes_bucket", now - 70, before),
            ("payload_bytes_bucket", now - 10, after),
        ] {
            samples.push((name, "default/web", "web-0", labels, at, value));
        }
    }
    let (app, shutdown, _dir) = test_setup_with_labelled_metrics(&samples).await;
    let (status, body) = get(app, "/v1/diagnostics").await;
    assert_eq!(status, StatusCode::OK);
    let snapshot: crate::bun::diagnostics::LocalDiagnosticSnapshot =
        serde_json::from_slice(&body).unwrap();
    let latency = snapshot.latency.value().expect("latency is available");
    assert_eq!(latency.len(), 1, "{latency:?}");
    let web = &latency[0];
    assert_eq!(
        (
            web.app.as_str(),
            web.namespace.as_str(),
            web.instance.as_str()
        ),
        ("web", "default", "web-0")
    );
    assert_eq!(web.metric, "http_request_duration_seconds");
    assert_eq!(web.bounds, vec!["0.1", "+Inf"]);
    // The rise from one sample to the next: 80 fast requests of 100.
    let counts: Vec<f64> = web.minutes.iter().map(|minute| minute.counts[1]).collect();
    assert_eq!(counts.iter().sum::<f64>(), 100.0, "{web:?}");
    assert_eq!(
        web.minutes
            .iter()
            .map(|minute| minute.counts[0])
            .sum::<f64>(),
        80.0
    );
    shutdown.cancel();
}

/// #2849: `/v1/top` gives an instance of an app that exports a latency
/// histogram its request rate beside p50 and p99, from the node's own
/// store; before any buckets arrive, it has none.
#[tokio::test]
async fn top_rows_carry_each_instances_request_rate_and_latency() {
    use crate::mayo::types::{MetricKey, Sample};

    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let mut agent = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    tokio::spawn(async move {
        agent.run().await;
    });
    let dir = tempfile::tempdir().unwrap();
    let mayo = Arc::new(RwLock::new(MayoStore::new(dir.path().to_path_buf())));
    let app = router(
        cmd_tx.clone(),
        Some(Arc::clone(&mayo)),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        9117,
        None,
    );
    let config = crate::config::Config::parse("[app.web]\nimage = \"myapp:v1\"\n").unwrap();
    let (events, mut events_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while events_rx.recv().await.is_some() {}

    let web = |body: &[u8]| {
        let rows: Vec<crate::bun::top::TopRow> = serde_json::from_slice(body).unwrap();
        rows.into_iter()
            .find(|row| row.instance.app_name == "web")
            .expect("a row for web")
    };
    let (status, body) = get(app.clone(), "/v1/top").await;
    assert_eq!(status, StatusCode::OK);
    let before = web(&body);
    assert_eq!(before.latency, None);

    // 100 requests in each of the last two intervals, 90 of the first
    // and all of the second under 100 ms: 10 requests a second.
    let now = Sample::now(0.0).timestamp;
    {
        let mut store = mayo.write().await;
        for (at, fast, all) in [
            (now - 30, 0.0, 0.0),
            (now - 20, 90.0, 100.0),
            (now - 10, 190.0, 200.0),
        ] {
            for (le, value) in [("0.1", fast), ("+Inf", all)] {
                let labels = std::collections::BTreeMap::from([
                    ("app".to_string(), "default/web".to_string()),
                    ("namespace".to_string(), "default".to_string()),
                    ("instance".to_string(), before.instance.id.clone()),
                    ("le".to_string(), le.to_string()),
                ]);
                let key = MetricKey::with_labels("http_request_duration_seconds_bucket", labels);
                store.insert(&key, Sample::at(at, value));
            }
        }
    }
    let (_, body) = get(app, "/v1/top").await;
    let latency = web(&body).latency.expect("latency once buckets arrive");
    assert_eq!(latency.metric, "http_request_duration_seconds");
    assert_eq!(latency.requests_per_second, 10.0);
    assert!(latency.p50.is_some_and(|p50| p50 < 0.1), "{latency:?}");
    shutdown.cancel();
}

/// #2847: the dashboard's throttling chart is computed at query time from
/// the two stored period counters: 100 x rate(throttled) / rate(periods).
#[tokio::test]
async fn the_chart_endpoint_draws_one_counter_as_a_percent_of_another() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let (app, shutdown, _dir) = test_setup_with_timed_metrics(&[
        (
            "process_cpu_periods_total",
            "default/web",
            "web-0",
            now - 20,
            1000.0,
        ),
        (
            "process_cpu_periods_total",
            "default/web",
            "web-0",
            now - 10,
            1100.0,
        ),
        (
            "process_cpu_throttled_periods_total",
            "default/web",
            "web-0",
            now - 20,
            300.0,
        ),
        (
            "process_cpu_throttled_periods_total",
            "default/web",
            "web-0",
            now - 10,
            338.0,
        ),
    ])
    .await;
    let (status, body) = get(
        app.clone(),
        "/v1/metrics/app/web/default/chart?name=process_cpu_throttled_periods_total\
         &kind=percent&over=process_cpu_periods_total",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let chart: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        chart["timestamps"],
        serde_json::json!([now - 10]),
        "{chart}"
    );
    assert_eq!(chart["series"][0]["values"], serde_json::json!([38.0]));

    // A percent of nothing is a bad request, not an empty chart.
    let (status, _) = get(
        app,
        "/v1/metrics/app/web/default/chart?name=process_cpu_throttled_periods_total&kind=percent",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    shutdown.cancel();
}

#[tokio::test]
async fn the_app_page_charts_what_the_app_exposes() {
    let (app, shutdown, _dir) = test_setup_with_metrics(&[
        ("http_requests_total", "default/web", 1.0),
        ("http_request_duration_seconds_sum", "default/web", 1.0),
        ("http_request_duration_seconds_count", "default/web", 1.0),
        ("http_request_duration_seconds_bucket", "default/web", 1.0),
    ])
    .await;
    let (status, body) = get(app, "/ui/app/web/default").await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body.to_vec()).unwrap();
    for endpoint in [
        "chart?name=process_cpu_percent&amp;kind=gauge",
        "chart?name=http_requests_total&amp;kind=rate",
        "chart?name=http_request_duration_seconds&amp;kind=mean",
        "chart?name=http_request_duration_seconds&amp;kind=quantile&amp;q=0.99",
    ] {
        assert!(html.contains(endpoint), "{endpoint} missing from {html}");
    }
    shutdown.cancel();
}

#[tokio::test]
async fn per_app_process_metric_is_queryable() {
    // OBS3: per-app (app-labelled) process metrics must be collectible and
    // then queryable through the per-app endpoint the dashboard and
    // autoscaler use. The collection loop labels them `namespace/app`; this
    // asserts that shape round-trips through the API's label filter.
    let (app, shutdown, _dir) = test_setup_with_metrics(&[
        ("process_cpu_percent", "default/web", 12.5),
        ("process_cpu_percent", "default/other", 99.0),
    ])
    .await;

    let (status, body) = get(app, "/v1/metrics/app/web/default?name=process_cpu_percent").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: MetricsQueryResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.data.len(), 1, "expected exactly web's metric");
    assert_eq!(parsed.data[0].value, 12.5);
    assert_eq!(parsed.data[0].metric_name, "process_cpu_percent");

    shutdown.cancel();
}

#[tokio::test]
async fn an_admin_opens_a_join_window_of_up_to_an_hour() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    let admit = |minutes: u64| format!(r#"{{"address": "192.168.1.60", "minutes": {minutes}}}"#);
    for (minutes, expected) in [
        (0, StatusCode::BAD_REQUEST),
        (61, StatusCode::BAD_REQUEST),
        (15, StatusCode::OK),
    ] {
        let status = post_status(
            app.clone(),
            "/v1/perimeter/admit",
            &plaintext,
            &admit(minutes),
        )
        .await;
        assert_eq!(status, expected, "{minutes} minutes");
    }
    shutdown.cancel();
}

#[tokio::test]
async fn a_node_that_isnt_an_appliance_refuses_to_stage_an_os() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    let (status, body) = post_authenticated(
        app,
        "/v1/os/stage",
        &plaintext,
        r#"{"rollout_id":"r","version":"2026.42.0","channel_url":"https://example/os-channel.json"}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(String::from_utf8_lossy(&body).contains("isn't an appliance"));
    shutdown.cancel();
}

/// Boot logs live on an appliance's ESP (#2149): any other node says it
/// has none, both when asked and when told where to send them.
#[tokio::test]
async fn a_node_that_isnt_an_appliance_has_no_boot_logs_to_send() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/os/boot-logs",
        &plaintext,
        r#"{"target":"10.42.0.1:6666"}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(String::from_utf8_lossy(&body).contains("isn't an appliance"));
    let response = app
        .oneshot(
            axum::http::Request::get("/v1/os/boot-logs")
                .header("Authorization", format!("Bearer {plaintext}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    shutdown.cancel();
}

/// Reading where boot logs go is anyone's; changing it is a cluster
/// admin's.
#[tokio::test]
async fn a_read_only_token_reads_boot_logs_but_cannot_change_them() {
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) = setup_with_auth(vec![token], None).await;
    let (status, _) = post_authenticated(
        app.clone(),
        "/v1/os/boot-logs",
        &plaintext,
        r#"{"target":null}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let response = app
        .oneshot(
            axum::http::Request::get("/v1/os/boot-logs")
                .header("Authorization", format!("Bearer {plaintext}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Past authorisation: refused only because this isn't an appliance.
    assert_eq!(response.status(), StatusCode::CONFLICT);
    shutdown.cancel();
}

/// Serve `council`'s router on a local port and return a client for it,
/// the token that stops the server, and the server task.
async fn served_client_for_council(
    council: Arc<crate::council::CouncilNode>,
) -> (
    crate::relish::client::BunClient,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let (app, shutdown, token) = router_for_council(council).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = crate::relish::client::BunClient::new_with_token(
        &format!("http://{}", listener.local_addr().unwrap()),
        Some(&token),
    );
    let serving = shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .unwrap();
    });
    (client, shutdown, server)
}

/// `relish apply` is a person waiting on a slow disk, not a loop that can
/// try again next tick: a commit slower than the background write timeout
/// still completes the apply instead of aborting it halfway.
#[tokio::test(start_paused = true)]
async fn a_commit_slower_than_the_write_timeout_still_completes_an_apply() {
    let council = seeded_council("slow-apply").await;
    let (client, shutdown, server) = served_client_for_council(council.clone()).await;
    council.slow_writes(crate::council::node::WRITE_TIMEOUT + std::time::Duration::from_secs(5));
    let permission = crate::config::Config::parse(
        "[permission.reader]\nactions = ['logs']\napps = ['web']\nnamespaces = ['default']\n",
    )
    .unwrap();
    let result = client.apply(&permission).await;
    assert!(
        result.is_ok(),
        "a slow commit aborted the apply: {result:?}"
    );
    assert!(
        council
            .desired_state()
            .await
            .permissions
            .contains_key("reader")
    );
    shutdown.cancel();
    server.await.unwrap();
}

/// A write that never commits ends the apply with an answer that says what
/// the caller can do: the outcome is unknown, and applying again is safe.
#[tokio::test(start_paused = true)]
async fn an_apply_whose_write_never_commits_says_it_is_safe_to_repeat() {
    let council = seeded_council("hung-apply").await;
    let (client, shutdown, server) = served_client_for_council(council.clone()).await;
    council.hang_writes();
    let permission = crate::config::Config::parse(
        "[permission.reader]\nactions = ['logs']\napps = ['web']\nnamespaces = ['default']\n",
    )
    .unwrap();
    let error = client.apply(&permission).await.unwrap_err().to_string();
    assert!(error.contains("outcome unknown"), "{error}");
    assert!(error.contains("safe to repeat"), "{error}");
    shutdown.cancel();
    server.await.unwrap();
}

#[tokio::test]
async fn apply_uses_committed_namespace_context_before_any_resource_write() {
    use crate::council::RaftRequest;
    let council = seeded_council("namespace-context-review2").await;
    let quota = crate::config::Config::parse("[namespace.existing]\ncpu = '2000m'\nmax_apps = 2\n")
        .unwrap()
        .namespace
        .remove("existing")
        .unwrap();
    council
        .write(RaftRequest::NamespaceSpec {
            name: "existing".into(),
            spec: Box::new(quota.clone()),
        })
        .await
        .unwrap();
    let (app, shutdown, token) = router_for_council(council.clone()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = crate::relish::client::BunClient::new_with_token(
        &format!("http://{}", listener.local_addr().unwrap()),
        Some(&token),
    );
    let serving = shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .unwrap();
    });
    let permission = crate::config::Config::parse(
        "[permission.reader]\nactions = ['logs']\napps = ['web']\nnamespaces = ['existing']\n",
    )
    .unwrap();
    let result = client.apply(&permission).await;
    assert!(
        result.is_ok(),
        "committed namespace was rejected: {result:?}"
    );
    let desired = council.desired_state().await;
    assert_eq!(desired.namespaces["existing"], quota);
    assert_eq!(
        desired.permissions["reader"],
        permission.permission["reader"]
    );
    let ghost = crate::config::Config::parse(
        "[permission.ghost]\nactions = ['logs']\napps = ['web']\nnamespaces = ['ghost']\n",
    )
    .unwrap();
    assert!(client.apply(&ghost).await.is_err());
    assert!(
        !council
            .desired_state()
            .await
            .permissions
            .contains_key("ghost")
    );
    // Apply validates build declarations; execution is the separate build route.
    let before_builds = council.desired_state().await;
    for (namespace, expected) in [("existing", true), ("ghost", false)] {
        let build = crate::config::Config::parse(&format!(
            "[build.web]\ncontext = '.'\ndestination = 'pickle://{namespace}/web:v1'\nnamespace = '{namespace}'\n"
        )).unwrap();
        let result = client.apply(&build).await;
        assert_eq!(
            result.is_ok(),
            expected,
            "build namespace={namespace}: {result:?}"
        );
        let after = council.desired_state().await;
        assert_eq!(after.namespaces, before_builds.namespaces);
        assert_eq!(after.permissions, before_builds.permissions);
        assert_eq!(after.apps, before_builds.apps);
    }
    shutdown.cancel();
    server.await.unwrap();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn follower_apply_defers_namespace_existence_to_the_authoritative_leader() {
    use crate::council::RaftRequest;
    let nodes = council_of(3).await;
    let leader_id = nodes[0].current_leader().await.unwrap();
    let leader = nodes[(leader_id - 1) as usize].clone();
    let follower = nodes
        .iter()
        .enumerate()
        .find(|(index, _)| *index + 1 != leader_id as usize)
        .unwrap()
        .1
        .clone();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while follower.current_leader().await != Some(leader_id) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("follower must know the elected leader before the HTTP request");
    let quota = crate::config::Config::parse("[namespace.existing]\ncpu = '2000m'\nmax_apps = 2\n")
        .unwrap()
        .namespace
        .remove("existing")
        .unwrap();
    leader
        .write(RaftRequest::NamespaceSpec {
            name: "existing".into(),
            spec: Box::new(quota.clone()),
        })
        .await
        .unwrap();
    let leader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = leader_listener.local_addr().unwrap().port();
    let follower_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let mut servers = Vec::new();
    let shutdown = CancellationToken::new();
    let client = crate::relish::client::BunClient::new_with_token(
        &format!("http://{}", follower_listener.local_addr().unwrap()),
        Some(&plaintext),
    );
    let reached_leader = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for (node, listener, is_leader) in [
        (leader.clone(), leader_listener, true),
        (follower, follower_listener, false),
    ] {
        let (commands, _receiver) = mpsc::channel(4);
        let store = crate::sesame::auth::new_token_store();
        store.write().await.push(token.clone());
        let mut app = router(
            commands,
            None,
            None,
            None,
            None,
            None,
            Some(node),
            Some(store),
            None,
            None,
            None,
            None,
            leader_port,
            None,
        );
        if is_leader {
            let reached = reached_leader.clone();
            app = app.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let reached = reached.clone();
                    async move {
                        if request.uri().path() == "/v1/apply" {
                            reached.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ));
        }
        let stop = shutdown.clone();
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
                .unwrap();
        }));
    }
    let valid = crate::config::Config::parse(
        "[permission.reader]\nactions = ['logs']\napps = ['web']\nnamespaces = ['existing']\n",
    )
    .unwrap();
    let accepted = client.apply(&valid).await;
    assert!(
        accepted.is_ok(),
        "follower rejected a committed namespace: {accepted:?}"
    );
    assert_eq!(leader.desired_state().await.namespaces["existing"], quota);
    assert_eq!(
        leader.desired_state().await.permissions["reader"],
        valid.permission["reader"]
    );
    let ghost = crate::config::Config::parse(
        "[permission.ghost]\nactions = ['logs']\napps = ['web']\nnamespaces = ['ghost']\n",
    )
    .unwrap();
    assert!(client.apply(&ghost).await.is_err());
    assert!(
        !leader
            .desired_state()
            .await
            .permissions
            .contains_key("ghost")
    );
    assert_eq!(
        reached_leader.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both existence decisions must reach the leader"
    );
    shutdown.cancel();
    for server in servers {
        server.await.unwrap();
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn dry_run_endpoint_preserves_namespace_identity_and_caller_scope() {
    use crate::bun::agent::CurrentResourceStatus;
    let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
    let agent = tokio::spawn(async move {
        let Some(AgentCommand::CurrentResources { response }) = cmd_rx.recv().await else {
            panic!("wrong agent request")
        };
        response
            .send(vec![
                CurrentResourceStatus {
                    resource: "app.team/web".into(),
                    image: Some("web:v1".into()),
                    fingerprint: Some("team-spec".into()),
                    owner: None,
                },
                CurrentResourceStatus {
                    resource: "app.other/web".into(),
                    image: Some("web:v1".into()),
                    fingerprint: Some("other-spec".into()),
                    owner: None,
                },
                CurrentResourceStatus {
                    resource: "job.team/migrate".into(),
                    image: Some("web:v1".into()),
                    fingerprint: None,
                    owner: None,
                },
            ])
            .unwrap();
    });
    let context = crate::sesame::auth::AuthContext {
        token_name: "team-reader".into(),
        principal_id: "token:test".into(),
        role: crate::sesame::types::ApiRole::ReadOnly,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: crate::sesame::types::ApiRole::ReadOnly,
        scoped_apps: Some(vec!["web".into()]),
        scoped_namespaces: Some(vec!["team".into()]),
    };
    let app = router(
        cmd_tx, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    )
    .layer(axum::Extension(context));
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/apps")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let rows: Vec<CurrentResourceStatus> =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].resource, "app.team/web");
    assert_eq!(rows[0].fingerprint.as_deref(), Some("team-spec"));
    agent.await.unwrap();
}

#[tokio::test]
async fn dry_run_endpoint_refuses_unavailable_agent_evidence() {
    let (cmd_tx, cmd_rx) = mpsc::channel(1);
    drop(cmd_rx);
    let app = router(
        cmd_tx, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    );
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/apps")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test(start_paused = true)]
async fn owned_log_metadata_refuses_a_stalled_agent_within_a_bounded_wait() {
    let (tx, mut held_commands) = mpsc::channel(16);
    let app = router(
        tx, None, None, None, None, None, None, None, None, None, None, None, 0, None,
    );
    let mut request = axum::http::Request::get("/v1/logs/migration/default")
        .body(Body::empty())
        .unwrap();
    let mut reader = deployer_context();
    reader.role = crate::sesame::types::ApiRole::ReadOnly;
    reader.scoped_apps = Some(vec!["migration".into()]);
    reader.scoped_namespaces = Some(vec!["default".into()]);
    request.extensions_mut().insert(reader);
    let response = tokio::time::timeout(std::time::Duration::from_secs(6), app.oneshot(request))
        .await
        .expect("owned metadata lookup did not end within its deadline")
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(matches!(
        held_commands.try_recv(),
        Ok(AgentCommand::ResolveExecutionLogs { .. })
    ));
    assert!(
        held_commands.try_recv().is_err(),
        "a timed-out lookup enqueued work"
    );
}

#[tokio::test(start_paused = true)]
async fn common_apply_refuses_missing_durable_storage_before_agent_work() {
    let (tx, mut commands) = mpsc::channel(16);
    let app = router(
        tx, None, None, None, None, None, None, None, None, None, None, None, 0, None,
    );
    let mut request = axum::http::Request::post("/v1/apply")
        .body(Body::from("[job.migration]\nimage='test:v1'\n"))
        .unwrap();
    let mut deployer = deployer_context();
    deployer.scoped_apps = Some(vec!["migration".into()]);
    deployer.scoped_namespaces = Some(vec!["default".into()]);
    request.extensions_mut().insert(deployer);
    let response = tokio::time::timeout(std::time::Duration::from_secs(6), app.oneshot(request))
        .await
        .expect("owned apply metadata lookup did not end within its deadline")
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(commands.try_recv().is_err());
    assert!(
        commands.try_recv().is_err(),
        "timed-out admission enqueued a deploy or run"
    );
}

// Durable admission owns a job name before an executor has dispatched it.
#[tokio::test]
async fn an_admitted_job_only_apply_owns_its_name_before_executor_dispatch() {
    let council = seeded_council("ordinary-common-ownership").await;
    let (cmd_tx, mut commands) = mpsc::channel(16);
    // No executor: admission may queue, but another operation cannot steal its name.
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
        None,
        None,
        None,
        None,
        None,
        0,
        None,
    );
    let ownership = tokio::spawn(async move {
        if commands.recv().await.is_some() {
            panic!("admission must not invoke the agent");
        }
    });
    let response = app
        .oneshot(
            axum::http::Request::post("/v1/apply")
                .body(Body::from("[job.migrate]\nimage='migration:v1'\n"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // A hang guard for Raft writes, as the settlement tests have (#2955).
    tokio::time::timeout(SETTLEMENT_DEADLINE, async {
        loop {
            if council
                .desired_state()
                .await
                .task_arrays
                .deployments()
                .any(|(_, record)| record.apps_committed)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let competing = crate::config::Config::parse(
        "[app.web]\nimage='web:v2'\n[job.migrate]\nimage='migration:v1'\nrun_before=['app.web']\n",
    )
    .unwrap();
    let result = council
        .write(crate::council::RaftRequest::TaskArray(Box::new(
            crate::meat::task_array_store::TaskArrayWrite::DeployBegin {
                operation_id: "55555555555555555555555555555555".into(),
                config: Box::new(competing),
                declared_images: Default::default(),
                now_epoch_secs: 1,
            },
        )))
        .await
        .unwrap();
    assert!(matches!(
        result,
        crate::council::CouncilResponse::Refused { .. }
    ));
    let desired = council.desired_state().await;
    assert!(desired.apps.is_empty());
    assert_eq!(desired.task_arrays.jobs().runs().count(), 1);
    ownership.abort();
    drop(response);
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn cluster_scheduled_apply_commits_apps_and_a_definition_without_an_immediate_run() {
    let (app, council, mut commands) = workload_admission_fixture("cluster-cron-common").await;
    let body = "[app.web]\nimage='web:v2'\n[job.tick]\nimage='test:v1'\nschedule='* * * * *'\n";
    let response = app
        .oneshot(
            axum::http::Request::post("/v1/apply")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // A hang guard for Raft writes, as the settlement tests have (#2955).
    let bytes = tokio::time::timeout(SETTLEMENT_DEADLINE, response.into_body().collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert!(
        parse_sse_events(&bytes)
            .iter()
            .any(|event| matches!(event, ApplyEvent::Complete { .. }))
    );
    let desired = council.desired_state().await;
    assert_eq!(desired.apps.len(), 1);
    assert_eq!(
        desired
            .task_arrays
            .jobs()
            .definition("default", "tick")
            .unwrap()
            .definition
            .cron
            .as_ref()
            .unwrap()
            .expression,
        "* * * * *"
    );
    // Let the leader tick a few times in the applied minute: a schedule never
    // fires in the minute it lands in.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let desired = council.desired_state().await;
    assert_eq!(desired.task_arrays.jobs().runs().count(), 0);
    assert!(commands.try_recv().is_err());
    council.shutdown().await.unwrap();
}

/// The deployment the hung-write tests share: one app gated behind one hook.
const HUNG_DEPLOYMENT_ID: &str = "55555555555555555555555555555555";
const HUNG_DEPLOYMENT_MANIFEST: &str =
    "[app.web]\nimage='web:v2'\n[job.migrate]\nimage='migration:v1'\nrun_before=['app.web']\n";

/// Begin the shared deployment and drive its `migrate` hook to a terminal
/// result through real Raft writes. Synthetic results are transition evidence
/// only; owned runtime tests separately qualify exits. Returns the hook's run.
async fn seed_finished_hook(council: &crate::council::CouncilNode, failed: bool) -> u64 {
    use crate::council::{CouncilResponse, RaftRequest};
    use crate::meat::task_array_store::TaskArrayWrite;
    let result = council
        .write(RaftRequest::TaskArray(Box::new(
            TaskArrayWrite::DeployBegin {
                operation_id: HUNG_DEPLOYMENT_ID.into(),
                config: Box::new(crate::config::Config::parse(HUNG_DEPLOYMENT_MANIFEST).unwrap()),
                declared_images: Default::default(),
                now_epoch_secs: 1,
            },
        )))
        .await
        .unwrap();
    assert!(!matches!(result, CouncilResponse::Refused { .. }));
    let arrays = council.desired_state().await.task_arrays;
    let run = arrays.deployment(HUNG_DEPLOYMENT_ID).unwrap().hook_runs["migrate"];
    let owner = crate::meat::NodeId::new("worker");
    let result = council
        .write(RaftRequest::TaskArray(Box::new(TaskArrayWrite::Sync {
            batch_id: run,
            now_epoch_secs: 2,
            results: vec![],
            grants: vec![(
                owner.clone(),
                crate::meat::index_set::IndexRangeSet::from_range(0..=0),
            )],
        })))
        .await
        .unwrap();
    assert!(!matches!(result, CouncilResponse::Refused { .. }));
    let result = council
        .write(RaftRequest::TaskArray(Box::new(TaskArrayWrite::Sync {
            batch_id: run,
            now_epoch_secs: 3,
            grants: vec![],
            results: vec![(
                owner,
                crate::meat::task_array_state::ChunkResult {
                    chunk: crate::meat::task_array::ChunkId(0),
                    attempt: 1,
                    succeeded: u32::from(!failed),
                    failed_count: u32::from(failed),
                    failed_indices: if failed {
                        crate::meat::index_set::IndexRangeSet::from_range(0..=0)
                    } else {
                        Default::default()
                    },
                    not_run: 0,
                    retried: 0,
                    retry_causes: Default::default(),
                    duration_counts: [0; 16],
                },
            )],
        })))
        .await
        .unwrap();
    assert!(!matches!(result, CouncilResponse::Refused { .. }));
    run
}

/// A stand-in agent for the hung-write tests: it answers the deploy-operations
/// query and forwards every other command, so a test can prove none arrived.
fn hung_write_router(
    council: Arc<crate::council::CouncilNode>,
    task_arrays: Option<Arc<crate::bun::task_array_leader::TaskArrayService>>,
) -> (axum::Router, mpsc::Receiver<AgentCommand>) {
    let (tx, mut incoming) = mpsc::channel(16);
    let (trace, commands) = mpsc::channel(16);
    tokio::spawn(async move {
        while let Some(command) = incoming.recv().await {
            match command {
                AgentCommand::DeployOperations { response } => {
                    let _ = response.send(crate::bun::deploy_operations::DeployOperationSnapshot {
                        active_deploys: Vec::new(),
                        history: Vec::new(),
                    });
                }
                other => {
                    let _ = trace.send(other).await;
                }
            }
        }
    });
    let app = router_with_upgrade(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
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
        "default".into(),
        None,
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
        task_arrays,
    );
    (app, commands)
}

/// The operator-facing write a hung-quorum test sends over HTTP.
#[derive(Clone, Copy)]
enum HungOperatorWrite {
    /// `POST /v1/apply` begins a deployment.
    Begin,
    /// `POST .../cancel` after the hook succeeded.
    CancelAfterSuccess,
    /// `POST .../cancel` after the hook failed.
    CancelAfterFailure,
}

async fn assert_hung_operator_write_has_a_bounded_error(boundary: HungOperatorWrite) {
    let council = seeded_council("common-hung-deployment").await;
    match boundary {
        HungOperatorWrite::Begin => {}
        HungOperatorWrite::CancelAfterSuccess => {
            seed_finished_hook(&council, false).await;
        }
        HungOperatorWrite::CancelAfterFailure => {
            seed_finished_hook(&council, true).await;
        }
    }
    let before = council.desired_state().await;
    council.hang_writes();
    // A one-second write timeout, as the stalled-settlement tests use: the
    // production 10 s left the 15 s bound below 5 s of slack on a timer
    // (#2955).
    let service = Arc::new(
        crate::bun::task_array_leader::TaskArrayService::new(None)
            .with_write_timeout(std::time::Duration::from_secs(1)),
    );
    let (app, mut commands) = hung_write_router(council.clone(), Some(service));
    let request = if matches!(boundary, HungOperatorWrite::Begin) {
        axum::http::Request::post("/v1/apply")
            .body(Body::from(HUNG_DEPLOYMENT_MANIFEST))
            .unwrap()
    } else {
        axum::http::Request::post(format!(
            "/v1/deploys/operations/{HUNG_DEPLOYMENT_ID}/cancel"
        ))
        .body(Body::empty())
        .unwrap()
    };
    let response = tokio::time::timeout(std::time::Duration::from_secs(15), app.oneshot(request))
        .await
        .expect("lost-quorum write did not return a bounded unavailable outcome")
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let after = council.desired_state().await;
    assert_eq!(after.apps, before.apps);
    assert_eq!(
        after.task_arrays, before.task_arrays,
        "uncertain publication or cancellation discarded durable intent"
    );
    assert!(commands.try_recv().is_err());
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn hung_common_begin_returns_bounded_unavailability_without_publication() {
    assert_hung_operator_write_has_a_bounded_error(HungOperatorWrite::Begin).await;
}
#[tokio::test]
async fn hung_cancel_after_a_successful_hook_preserves_the_exact_intent_and_app_gate() {
    assert_hung_operator_write_has_a_bounded_error(HungOperatorWrite::CancelAfterSuccess).await;
}
#[tokio::test]
async fn hung_cancel_after_a_failed_hook_preserves_the_exact_failure_and_app_gate() {
    assert_hung_operator_write_has_a_bounded_error(HungOperatorWrite::CancelAfterFailure).await;
}

/// The settlement write the leader issues on its own once a deployment's
/// hook has finished. No operator request carries either one.
#[derive(Clone, Copy, PartialEq)]
enum StalledSettlement {
    /// The hook succeeded: `JobApplyCommit` publishes the apps.
    Commit,
    /// The hook failed: `DeployCancel` settles the deployment.
    FailedHook,
}

/// Stall the leader's real settlement write and prove it is bounded: the
/// leader abandons the hung write at its write timeout (`WRITE_TIMEOUT` in
/// production, one second here) and tries again on a later tick, rather
/// than wedging its loop. Meanwhile the durable intent
/// stays exactly as it was, no agent is told to publish, and a failed hook
/// never even attempts publication.
async fn assert_stalled_settlement_is_bounded(settlement: StalledSettlement) {
    use crate::bun::task_array_leader::TaskArrayService;
    use crate::council::RaftRequest;
    use crate::meat::task_array_state::TaskArrayStatus;
    use crate::meat::task_array_store::TaskArrayWrite;

    let council = seeded_council("stalled-settlement").await;
    let failed = settlement == StalledSettlement::FailedHook;
    let run = seed_finished_hook(&council, failed).await;
    let before = council.desired_state().await;
    let record = before.task_arrays.deployment(HUNG_DEPLOYMENT_ID).unwrap();
    assert!(!record.apps_committed && !record.cancelled() && !record.completed);
    assert_eq!(
        before.task_arrays.get(run).unwrap().state.status(),
        if failed {
            TaskArrayStatus::CompletedWithFailures
        } else {
            TaskArrayStatus::Succeeded
        }
    );

    council.hang_writes();
    // The router starts the leader loop, whose first tick settles.
    let write_timeout = std::time::Duration::from_secs(1);
    let service = Arc::new(TaskArrayService::new(None).with_write_timeout(write_timeout));
    let (_app, mut commands) = hung_write_router(council.clone(), Some(service));

    let is_commit = |request: &RaftRequest| {
        matches!(request, RaftRequest::JobApplyCommit { operation_id, .. }
            if operation_id == HUNG_DEPLOYMENT_ID)
    };
    let is_cancel = |request: &RaftRequest| {
        matches!(request, RaftRequest::TaskArray(write)
            if matches!(write.as_ref(), TaskArrayWrite::DeployCancel { operation_id, .. }
                if operation_id == HUNG_DEPLOYMENT_ID))
    };
    let attempts = || {
        council
            .hung_writes()
            .into_iter()
            .filter(|(_, request)| match settlement {
                StalledSettlement::Commit => is_commit(request),
                StalledSettlement::FailedHook => is_cancel(request),
            })
            .map(|(at, _)| at)
            .collect::<Vec<_>>()
    };
    // The second attempt can only come once the first is abandoned. A
    // healthy leader retries on its next tick (with no schedule the tick
    // makes no `CronObserve` write to hang on, #2587), about 3 s in all.
    // A wedged leader never retries, so the bound is only a hang guard; the
    // 10 s it used to be left a starved runtime's ticks 3x (#2955).
    let bound = SETTLEMENT_DEADLINE;
    let started = tokio::time::Instant::now();
    while attempts().len() < 2 {
        let seen = attempts().len();
        assert!(
            started.elapsed() < bound,
            "{} (waited {bound:?})",
            if seen == 0 {
                "the leader never attempted the settlement write"
            } else {
                "the leader never retried its hung settlement write: the stall wedged settlement"
            }
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let attempts = attempts();
    assert!(
        attempts[1] - attempts[0] >= write_timeout,
        "the leader gave up on the settlement write before its write timeout: {:?}",
        attempts[1] - attempts[0]
    );
    if failed {
        assert!(
            !council
                .hung_writes()
                .iter()
                .any(|(_, request)| is_commit(request)),
            "a failed hook must never attempt app publication"
        );
    }

    let after = council.desired_state().await;
    assert_eq!(after.apps, before.apps, "the app gate opened");
    assert_eq!(
        after.task_arrays, before.task_arrays,
        "a stalled settlement changed the durable intent"
    );
    assert!(
        commands.try_recv().is_err(),
        "an agent was told to act while settlement was stalled"
    );
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn hung_common_commit_is_bounded_and_preserves_the_exact_successful_hook_and_app_gate() {
    assert_stalled_settlement_is_bounded(StalledSettlement::Commit).await;
}
#[tokio::test]
async fn hung_failed_hook_settlement_is_bounded_and_preserves_the_exact_failure_and_app_gate() {
    assert_stalled_settlement_is_bounded(StalledSettlement::FailedHook).await;
}

/// Commit `request` the way the planner does, against the log position read
/// just before it. The router's task-array loop commits its cron clock on
/// its own timer, and an entry landing in between makes the state machine
/// refuse the plan with "admission revision changed" (#735, #1331), so the
/// fixture plans again, as `tests/suite/admission_fixture.rs` does. Every
/// other response is returned unchanged.
pub(super) async fn write_admission_fixture(
    council: &crate::council::CouncilNode,
    request: crate::council::RaftRequest,
) -> Result<crate::council::CouncilResponse, crate::council::CouncilError> {
    const MAX_PLANS: usize = 8;
    let mut plans = 0;
    loop {
        plans += 1;
        let previous = council.desired_state().await.last_applied_log;
        let planned = match request.clone() {
            crate::council::RaftRequest::SchedulingDecision(decision) => {
                crate::council::RaftRequest::SchedulingDecisions {
                    expected_log_id: previous,
                    decisions: vec![decision],
                }
            }
            other => other,
        };
        let response = council.write(planned).await?;
        match &response {
            crate::council::CouncilResponse::Refused { reason }
                if reason == "admission revision changed" && plans < MAX_PLANS =>
            {
                continue;
            }
            _ => return Ok(response),
        }
    }
}

#[tokio::test]
async fn cluster_webhook_202_waits_for_replicated_trigger_admission() {
    let council = seeded_council("webhook-durable-admission").await;
    let (app, _receiver, shutdown) =
        webhook_setup_for_council("hooksecret", 10, Some(council.clone()));
    let body = br#"{"after":"abc123"}"#;
    let status = post_webhook(
        &app,
        body,
        &[
            ("x-hub-signature-256", github_signature("hooksecret", body)),
            ("x-github-delivery", "durable-admission".into()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let state = council.desired_state().await;
    let sync = state
        .gitops_sync_state
        .expect("202 must record a durable pending trigger");
    let sync = serde_json::to_value(sync).unwrap();
    assert_eq!(sync["requested_generation"], 1);
    assert_eq!(sync["completed_generation"], 0);
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn cluster_webhook_without_a_leader_is_never_accepted_and_remains_retryable() {
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    let council = Arc::new(
        crate::council::CouncilNode::new(
            1,
            crate::council::types::CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, InMemoryRaftRouter::new()),
            crate::council::log_store::MemLogStore::new(),
            crate::council::state_machine::CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    let (app, mut receiver, shutdown) =
        webhook_setup_for_council("hooksecret", 10, Some(council.clone()));
    let body = br#"{"after":"abc123"}"#;
    let headers = [
        ("x-hub-signature-256", github_signature("hooksecret", body)),
        ("x-github-delivery", "retry-after-no-leader".into()),
    ];
    assert_eq!(
        post_webhook(&app, body, &headers).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(receiver.try_recv().is_err());
    council
        .initialize(std::collections::BTreeMap::from([(
            1,
            crate::council::types::CouncilNodeInfo {
                addr: "127.0.0.1:9444".parse().unwrap(),
                name: "node-1".into(),
            },
        )]))
        .await
        .unwrap();
    let mut metrics = council.metrics();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if council.is_leader().await {
                break;
            }
            metrics.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        post_webhook(&app, body, &headers).await,
        StatusCode::ACCEPTED
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_follower_forwards_the_signed_webhook_and_handover_keeps_its_admitted_trigger() {
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};
    let transport = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    let mut listeners = Vec::new();
    let mut members = std::collections::BTreeMap::new();
    let mut directory = crate::mustard::directory::NodeDirectory::default();
    for id in 1u64..=3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let name = format!("node-{id}");
        directory.endpoints.insert(
            crate::meat::NodeId::new(&name),
            crate::mustard::directory::NodeEndpoints {
                api_address: address,
                reporting_address: address,
            },
        );
        members.insert(
            id,
            CouncilNodeInfo {
                addr: address,
                name,
            },
        );
        let node = Arc::new(
            crate::council::CouncilNode::new(
                id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(id, transport.clone()),
                crate::council::log_store::MemLogStore::new(),
                crate::council::state_machine::CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        transport.register(id, &node).await;
        nodes.push(node);
        listeners.push(listener);
    }
    nodes[0].initialize(members).await.unwrap();
    let mut metrics = nodes[0].metrics();
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        loop {
            if nodes[0].is_leader().await {
                break;
            }
            metrics.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    for node in nodes.iter().skip(1) {
        let mut replicated = node.metrics();
        tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
            loop {
                if node.current_leader().await == Some(1) {
                    break;
                }
                replicated.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
    let (_directory_tx, directory_rx) = tokio::sync::watch::channel(directory);
    let mut routers = Vec::new();
    let mut receivers = Vec::new();
    let mut shutdowns = Vec::new();
    let mut servers = Vec::new();
    for (node, listener) in nodes.iter().zip(listeners) {
        let (router, receiver, shutdown) =
            webhook_setup_for_council("hooksecret", 10, Some(node.clone()));
        let router = router.layer(axum::Extension(LeaderDirectory(directory_rx.clone())));
        let serving = router.clone();
        servers.push(tokio::spawn(async move {
            axum::serve(listener, serving).await.unwrap()
        }));
        routers.push(router);
        receivers.push(receiver);
        shutdowns.push(shutdown);
    }
    let body = br#"{"after":"abc123","exact":"raw body must reach the leader"}"#;
    let headers = [
        ("x-hub-signature-256", github_signature("hooksecret", body)),
        ("x-github-delivery", "handover-admission".into()),
    ];
    assert_eq!(
        post_webhook(&routers[2], body, &headers).await,
        StatusCode::ACCEPTED
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), receivers[0].recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        receivers[2].try_recv().is_err(),
        "a follower must not consume the accepted trigger locally"
    );
    let admitted =
        serde_json::to_value(nodes[0].desired_state().await.gitops_sync_state.unwrap()).unwrap();
    assert_eq!(admitted["requested_generation"], 1);
    assert_eq!(admitted["completed_generation"], 0);
    // The exact nudge has been received, but no sync has run. Stop its leader
    // through an explicit gate and prove its successor still owns that work.
    let stop = Arc::new(tokio::sync::Notify::new());
    let released = stop.clone();
    let old = nodes[0].clone();
    let handover = tokio::spawn(async move {
        released.notified().await;
        old.shutdown().await.unwrap();
    });
    stop.notify_one();
    handover.await.unwrap();
    servers[0].abort();
    let mut following = nodes[1].metrics();
    let leader_id = tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        loop {
            if let Some(id) = nodes[1].current_leader().await
                && id != 1
            {
                break id;
            }
            following.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let index = leader_id as usize - 1;
    assert!(nodes[index].is_leader().await);
    let pending = serde_json::to_value(
        nodes[index]
            .desired_state()
            .await
            .gitops_sync_state
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pending["requested_generation"], 1);
    assert_eq!(pending["completed_generation"], 0);
    // A successor with a fresh local validator still rejects the committed receipt.
    let (fresh_validator_router, _fresh_receiver, fresh_shutdown) =
        webhook_setup_for_council("hooksecret", 10, Some(nodes[index].clone()));
    assert_eq!(
        post_webhook(&fresh_validator_router, body, &headers).await,
        StatusCode::UNAUTHORIZED
    );
    fresh_shutdown.cancel();
    for shutdown in shutdowns {
        shutdown.cancel();
    }
    for server in servers {
        server.abort();
    }
    for node in nodes.iter().skip(1) {
        node.shutdown().await.unwrap();
    }
}

/// A single-node council that leads, with a GitOps config whose webhook
/// secret is `secret`, sealed under the cluster master key.
async fn council_with_gitops_secret(tag: &str, secret: &str) -> Arc<crate::council::CouncilNode> {
    let council = seeded_council_with_ikm(tag).await;
    let config: crate::lettuce::types::GitOpsConfig = toml::from_str(&format!(
        "repo = \"https://example.invalid/config\"\nwebhook_secret = \"{secret}\"\n"
    ))
    .unwrap();
    let stored = crate::lettuce::types::StoredGitOpsConfig::seal(
        &config,
        council.wrapping_ikm().map(|key| key.as_slice()),
    )
    .unwrap();
    council
        .write(crate::council::types::RaftRequest::GitOpsConfigSet {
            config: Some(Box::new(stored)),
            seed: false,
        })
        .await
        .unwrap();
    council
}

/// #2388: the webhook route is public, so a request that fails the
/// signature check must cost the node as little as possible. It used to
/// clone the whole desired state to read one field before checking.
#[tokio::test]
async fn a_webhook_with_a_bad_signature_never_clones_the_desired_state() {
    let council = council_with_gitops_secret("webhook-bad-sig-clone", "secret").await;
    let (app, mut receiver, shutdown) =
        webhook_setup_for_council("other-local-secret", 10, Some(council.clone()));
    let before = council.full_desired_reads();
    let status = post_webhook(
        &app,
        br#"{"after":"abc"}"#,
        &[
            ("x-hub-signature-256", "sha256=00".to_string()),
            ("x-github-delivery", "d1".to_string()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        council.full_desired_reads(),
        before,
        "a junk webhook cloned the whole desired state"
    );
    assert!(receiver.try_recv().is_err());
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// #2388: a genuine delivery reads only the GitOps config too, and is
/// checked against the cluster's secret, not this node's.
#[tokio::test]
async fn a_webhook_with_a_good_signature_never_clones_the_desired_state() {
    let council = council_with_gitops_secret("webhook-good-sig-clone", "secret").await;
    let (app, _receiver, shutdown) =
        webhook_setup_for_council("other-local-secret", 10, Some(council.clone()));
    let body = br#"{"after":"abc"}"#;
    let before = council.full_desired_reads();
    let status = post_webhook(
        &app,
        body,
        &[
            ("x-hub-signature-256", github_signature("secret", body)),
            ("x-github-delivery", "d1".to_string()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        council.full_desired_reads(),
        before,
        "an admitted webhook cloned the whole desired state"
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

fn webhook_boundary_setup(
    secret: &str,
    rate_limit: u32,
    council: Option<Arc<crate::council::CouncilNode>>,
    membership: Option<Arc<tokio::sync::RwLock<Vec<NodeMembershipInfo>>>>,
) -> (
    Router,
    mpsc::Receiver<()>,
    CancellationToken,
    Arc<tokio::sync::Mutex<crate::lettuce::webhook::WebhookValidator>>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());
    tokio::spawn(async move {
        agent.run().await;
    });

    let (webhook_tx, webhook_rx) = mpsc::channel::<()>(4);
    let validator = Arc::new(tokio::sync::Mutex::new(
        crate::lettuce::webhook::WebhookValidator::new(secret, rate_limit),
    ));
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        council,
        None,
        None,
        None,
        membership,
        Some(webhook_tx),
        Some(validator.clone()),
        9117,
        None,
        None,
        None,
        "default".to_string(),
        None,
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
    // Own canceled-request cleanup in this fixture. On an intended old-source
    // timeout, this layer drops the real handler before either held lock opens.
    let app = app.layer(axum::middleware::from_fn_with_state(
        shutdown.clone(),
        async |State(stop): State<CancellationToken>,
               request: axum::extract::Request,
               next: axum::middleware::Next| {
            tokio::select! {
                _ = stop.cancelled() => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                response = next.run(request) => response,
            }
        },
    ));
    (app, webhook_rx, shutdown, validator)
}

async fn boundary_post_webhook(
    address: std::net::SocketAddr,
    delivery: &str,
) -> Result<StatusCode, String> {
    let body = br#"{"after":"abc123"}"#;
    let request = reqwest::Client::new()
        .post(format!("http://{address}/v1/gitops/webhook"))
        .header("x-hub-signature-256", github_signature("hooksecret", body))
        .header("x-github-delivery", delivery)
        .body(body.to_vec());
    // Old handlers never returned at all. Twice the five-second budget
    // still tells one that answers at its budget from one that hangs; the
    // 5.5 s this used to allow left a busy host half a second for the
    // connect, the routing and the body (#2955).
    let response = tokio::time::timeout(super::gitops::WEBHOOK_ADMISSION_TIMEOUT * 2, async {
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status();
        response.bytes().await.map_err(|error| error.to_string())?;
        Ok::<_, String>(status)
    })
    .await
    .map_err(|_| "webhook did not return within twice its admission budget".to_owned())??;
    Ok(response)
}

#[tokio::test]
async fn whole_webhook_budget_bounds_a_held_validator_and_exact_id_remains_retryable() {
    let council = seeded_council("webhook-held-validator-boundary").await;
    let (app, mut receiver, shutdown, validator) =
        webhook_boundary_setup("hooksecret", 1, Some(council.clone()), None);
    let held = validator.lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let result = boundary_post_webhook(address, "held-validator-exact-id").await;
    let admission_absent = council.desired_state().await.gitops_sync_state.is_none();
    let wake_absent = receiver.try_recv().is_err();
    if !matches!(result, Ok(StatusCode::SERVICE_UNAVAILABLE)) {
        // Drop the blocked HTTP handler before unlocking, so an intended red
        // cannot accidentally create a late trigger during fixture cleanup.
        shutdown.cancel();
        council.shutdown().await.unwrap();
        drop(held);
        server.abort();
        let _ = server.await;
        panic!(
            "whole validator wait must return 503: {result:?}; no admission={admission_absent}, no wake={wake_absent}"
        );
    }
    assert!(
        admission_absent && wake_absent,
        "timed-out validator wait admitted work"
    );
    drop(held);
    let retry = boundary_post_webhook(address, "held-validator-exact-id").await;
    let state = council.desired_state().await;
    let wake = receiver.try_recv().is_ok();
    shutdown.cancel();
    council.shutdown().await.unwrap();
    server.abort();
    let _ = server.await;
    assert_eq!(retry.unwrap(), StatusCode::ACCEPTED);
    let sync = state.gitops_sync_state.unwrap();
    assert_eq!(
        (sync.requested_generation, sync.completed_generation),
        (1, 0)
    );
    assert!(wake, "healthy retry must wake its admitted leader");
}

#[tokio::test]
async fn whole_webhook_budget_bounds_held_follower_metadata_and_restores_reservations() {
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};
    let transport = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    let mut listeners = Vec::new();
    let mut members = std::collections::BTreeMap::new();
    let mut membership = Vec::new();
    for id in 1u64..=3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let name = format!("boundary-node-{id}");
        members.insert(
            id,
            CouncilNodeInfo {
                addr: address,
                name: name.clone(),
            },
        );
        membership.push(NodeMembershipInfo {
            node_id: crate::meat::NodeId::new(&name),
            address,
            api_advertised: true,
            jobs: None,
        });
        let node = Arc::new(
            crate::council::CouncilNode::new(
                id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(id, transport.clone()),
                crate::council::log_store::MemLogStore::new(),
                crate::council::state_machine::CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        transport.register(id, &node).await;
        nodes.push(node);
        listeners.push(listener);
    }
    nodes[0].initialize(members).await.unwrap();
    for node in &nodes {
        let mut metrics = node.metrics();
        tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
            while node.current_leader().await != Some(1) {
                metrics.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
    let membership = Arc::new(tokio::sync::RwLock::new(membership));
    let held = membership.write().await;
    let mut receivers = Vec::new();
    let mut stops = Vec::new();
    let mut servers = Vec::new();
    let mut addresses = Vec::new();
    for (node, listener) in nodes.iter().zip(listeners) {
        addresses.push(listener.local_addr().unwrap());
        let (app, receiver, shutdown, _) = webhook_boundary_setup(
            "hooksecret",
            1,
            Some(node.clone()),
            Some(membership.clone()),
        );
        // No LeaderDirectory layer: this exercises the actual locked metadata
        // fallback used when gossip has no advertised directory entry.
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap()
        }));
        receivers.push(receiver);
        stops.push(shutdown);
    }
    let result = boundary_post_webhook(addresses[2], "held-metadata-exact-id").await;
    let mut admission_absent = true;
    for node in &nodes {
        admission_absent &= node.desired_state().await.gitops_sync_state.is_none();
    }
    let wake_absent = receivers
        .iter_mut()
        .all(|receiver| receiver.try_recv().is_err());
    if !matches!(result, Ok(StatusCode::SERVICE_UNAVAILABLE)) {
        for stop in &stops {
            stop.cancel();
        }
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
        drop(held);
        for server in servers {
            server.abort();
            let _ = server.await;
        }
        panic!(
            "whole metadata wait must return 503: {result:?}; no admission={admission_absent}, no wake={wake_absent}"
        );
    }
    assert!(
        admission_absent && wake_absent,
        "timed-out metadata lookup admitted work"
    );
    drop(held);
    let retry = boundary_post_webhook(addresses[2], "held-metadata-exact-id").await;
    let state = nodes[0].desired_state().await;
    let leader_wake = receivers[0].try_recv().is_ok();
    let follower_wake = receivers[2].try_recv().is_ok();
    for stop in &stops {
        stop.cancel();
    }
    for node in &nodes {
        node.shutdown().await.unwrap();
    }
    for server in servers {
        server.abort();
        let _ = server.await;
    }
    assert_eq!(retry.unwrap(), StatusCode::ACCEPTED);
    let sync = state.gitops_sync_state.unwrap();
    assert_eq!(
        (sync.requested_generation, sync.completed_generation),
        (1, 0)
    );
    assert!(
        leader_wake && !follower_wake,
        "only the admitted leader consumes the wakeup"
    );
}

/// #709 through the API: a rotation answers with the new and retiring key
/// ids, JWKS then publishes both, the old key is in the retiring list until
/// its window ends, and the step is audited.
#[tokio::test]
async fn rotating_the_signing_key_publishes_both_keys_and_is_audited() {
    use crate::sesame::oidc::RotatedSigningKey;
    let council = seeded_council_with_ikm("signing-key-rotation").await;
    let before = council.security_state().await;
    let old = before.oidc_signing_config.clone().unwrap();
    let (admin, tok) = named_user_token("root-op", crate::sesame::types::ApiRole::Admin);
    let token_store = crate::sesame::auth::new_token_store();
    *token_store.write().await = vec![admin];
    let events = Arc::new(RwLock::new(crate::bun::events::EventStore::new()));
    let (cmd_tx, _cmd_rx) = mpsc::channel(32);
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&council)),
        Some(token_store),
        None,
        None,
        None,
        None,
        9117,
        Some(Arc::clone(&events)),
    );
    let send = |method: &'static str, uri: &'static str| {
        let app = app.clone();
        let tok = tok.clone();
        async move {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("authorization", format!("Bearer {tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, body)
        }
    };

    let (status, body) = send("POST", "/v1/identity/signing-key/rotate").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let rotated: RotatedSigningKey = serde_json::from_slice(&body).unwrap();
    assert_eq!(rotated.retiring_key_id, old.key_id);
    assert_ne!(rotated.key_id, old.key_id);

    let after = council.security_state().await;
    assert_eq!(
        after.oidc_signing_config.as_ref().unwrap().key_id,
        rotated.key_id
    );
    assert_eq!(after.retiring_oidc_keys.len(), 1);
    assert_eq!(after.retiring_oidc_keys[0].not_after, rotated.retire_after);

    let (status, body) = send("GET", "/v1/identity/jwks").await;
    assert_eq!(status, StatusCode::OK);
    let jwks: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let kids: Vec<&str> = jwks["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["kid"].as_str().unwrap())
        .collect();
    assert_eq!(kids, [rotated.key_id.as_str(), old.key_id.as_str()]);

    let recorded = events.read().await.recent(20, None, None);
    let audit = recorded
        .iter()
        .find(|event| event.action.as_deref() == Some("identity.signing_key_rotated"))
        .expect("the rotation is audited");
    assert_eq!(audit.details.get("key_id"), Some(&rotated.key_id));
    assert_eq!(audit.details.get("retiring_key_id"), Some(&old.key_id));
}

/// #709: a rotation reaches every node. A follower's replica carries the
/// new key and the retiring one, so its verifier, refreshed from that
/// replica as Bun refreshes it, accepts tokens from both keys.
#[tokio::test]
async fn a_signing_key_rotation_reaches_every_node() {
    let (nodes, _network) = council_and_network(3).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let ikm = [8u8; 32];
    let issuer = "https://every-node";
    let old = crate::sesame::oidc::generate_oidc_keypair(issuer, &ikm).unwrap();
    let new = crate::sesame::oidc::generate_oidc_keypair(issuer, &ikm).unwrap();
    nodes[0]
        .write(crate::council::RaftRequest::SecurityStateInit(Box::new(
            crate::sesame::types::SecurityState {
                oidc_signing_config: Some(old.clone()),
                ..Default::default()
            },
        )))
        .await
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    nodes[0]
        .write(crate::council::RaftRequest::RotateOidcSigningKey {
            signing_key: new.clone(),
            retire_after_unix_secs: now + crate::sesame::oidc::RETIRING_KEY_WINDOW_SECS,
            now_unix_secs: now,
        })
        .await
        .unwrap();

    let token = |config: &crate::sesame::types::OidcSigningConfig| {
        let claims = crate::sesame::types::WorkloadJwtClaims {
            iss: issuer.to_string(),
            sub: "spiffe://test/ns/default/app/api".to_string(),
            aud: vec![crate::sesame::oidc::api_audience("test")],
            exp: now + 600,
            iat: now,
            namespace: "default".to_string(),
            app: "api".to_string(),
            cluster: "test".to_string(),
            node: "node-1".to_string(),
            instance: "api-g1-0".to_string(),
        };
        crate::sesame::oidc::mint_jwt(&claims, config, &ikm).unwrap()
    };
    let (old_token, new_token) = (token(&old), token(&new));
    for follower in &nodes[1..] {
        let replicated = tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
            loop {
                let state = follower.security_state().await;
                if state.oidc_signing_config.as_ref() == Some(&new) {
                    return state;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the rotation reached the follower");
        let verifier = crate::sesame::auth::WorkloadJwtVerifier::new(old.clone(), "test");
        verifier.refresh(&replicated, now);
        assert!(
            verifier.verify(&old_token).is_some(),
            "old token refused on a follower"
        );
        assert!(
            verifier.verify(&new_token).is_some(),
            "new token refused on a follower"
        );
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #709: rotation is leader only. A follower answers 421 and changes
/// nothing, so the operator knows to ask the leader.
#[tokio::test]
async fn rotating_the_signing_key_is_refused_on_a_follower() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (nodes, _network) = council_and_network(3).await;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while !nodes[0].is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let follower = router_over(nodes[1].clone(), admin);
    let (status, reply) = send_bounded(
        follower,
        "POST",
        "/v1/identity/signing-key/rotate",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::MISDIRECTED_REQUEST, "{reply}");
    assert!(
        nodes[0]
            .security_state()
            .await
            .retiring_oidc_keys
            .is_empty()
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// F04 R4 through the API: prepare answers with a CSR the operator can
/// sign, and each step refuses what it should.
#[tokio::test]
async fn ca_rotation_routes_hand_out_a_csr_and_refuse_bad_steps() {
    use crate::sesame::ca_rotation::PreparedRotation;
    let council = seeded_council_with_ikm("ca-rotation-routes").await;
    let (app, shutdown, tok) = router_for_council(council.clone()).await;
    let post = |uri: &'static str, body: String| {
        let app = app.clone();
        let tok = tok.clone();
        async move {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("authorization", format!("Bearer {tok}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, body)
        }
    };

    // Nothing to finalise, and a typo is not a role.
    let (status, _) = post("/v1/ca/rotation/finalize", r#"{"role":"Node"}"#.into()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post("/v1/ca/rotation/prepare", r#"{"role":"Nodes"}"#.into()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post("/v1/ca/rotation/prepare", r#"{"role":"Root"}"#.into()).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the root isn't an intermediate"
    );

    let (status, body) = post("/v1/ca/rotation/prepare", r#"{"role":"Node"}"#.into()).await;
    assert_eq!(status, StatusCode::OK);
    let prepared: PreparedRotation = serde_json::from_slice(&body).unwrap();
    assert_eq!(prepared.generation, 1);
    let security = council.security_state().await;
    let root = security
        .active_ca(crate::sesame::types::CaRole::Root)
        .unwrap();
    assert_eq!(
        prepared.root_fingerprint,
        crate::sesame::identity_store::root_ca_fingerprint(&root.certificate_der)
    );
    assert_eq!(security.pending_intermediates.len(), 1);

    // A certificate another root signed for that CSR is refused, and the
    // rotation doesn't begin.
    use base64::Engine as _;
    let foreign =
        crate::sesame::ca::generate_root_ca("elsewhere", crate::sesame::types::SerialNumber(1))
            .unwrap();
    let certificate = crate::sesame::ca::sign_intermediate_csr(
        &base64::engine::general_purpose::STANDARD
            .decode(&prepared.csr_b64)
            .unwrap(),
        crate::sesame::types::CaRole::Node,
        "elsewhere",
        crate::sesame::types::SerialNumber(prepared.serial),
        &foreign.private_key_der,
        &foreign.ca.certificate_der,
    )
    .unwrap();
    let body = serde_json::to_string(&crate::sesame::ca_rotation::SignedIntermediate {
        role: crate::sesame::types::CaRole::Node,
        certificate_b64: base64::engine::general_purpose::STANDARD.encode(certificate),
    })
    .unwrap();
    let (status, body) = post("/v1/ca/rotation/begin", body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("not signed by the active root"),
        "{json}"
    );
    assert!(
        council
            .security_state()
            .await
            .retiring_ca(crate::sesame::types::CaRole::Node)
            .is_none()
    );
    shutdown.cancel();
}

/// `POST /v1/cluster/elect` on a follower holds the leader's elections, then
/// campaigns until another voter leads, and names the leader that took over
/// (#755). Before, it fired one campaign that the old leader often won back.
#[tokio::test]
async fn electing_on_a_follower_moves_leadership_off_the_leader() {
    let nodes = council_of(3).await;
    let leader_id = nodes[0].current_leader().await.unwrap();
    let leader = nodes[(leader_id - 1) as usize].clone();
    let follower = nodes
        .iter()
        .find(|node| node.raft().metrics().borrow().id != leader_id)
        .unwrap()
        .clone();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while follower.current_leader().await != Some(leader_id) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("follower must know the elected leader before the HTTP request");
    leader
        .write(crate::council::RaftRequest::Noop)
        .await
        .unwrap();

    let leader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = leader_listener.local_addr().unwrap().port();
    let follower_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let follower_address = follower_listener.local_addr().unwrap();
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let holds_reached_leader = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shutdown = CancellationToken::new();
    let mut servers = Vec::new();
    for (node, listener, is_leader) in [
        (leader.clone(), leader_listener, true),
        (follower.clone(), follower_listener, false),
    ] {
        let (commands, _receiver) = mpsc::channel(4);
        let store = crate::sesame::auth::new_token_store();
        store.write().await.push(token.clone());
        let mut app = router(
            commands,
            None,
            None,
            None,
            None,
            None,
            Some(node),
            Some(store),
            None,
            None,
            None,
            None,
            leader_port,
            None,
        );
        if is_leader {
            let reached = holds_reached_leader.clone();
            app = app.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let reached = reached.clone();
                    async move {
                        if request.uri().path() == "/v1/cluster/elect"
                            && request
                                .headers()
                                .contains_key(super::nodes::ELECT_HOLD_HEADER)
                        {
                            reached.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ));
        }
        let stop = shutdown.clone();
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
                .unwrap();
        }));
    }

    let response = reqwest::Client::new()
        .post(format!("http://{follower_address}/v1/cluster/elect"))
        .bearer_auth(&plaintext)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(
        holds_reached_leader.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the leader must hold its elections before the campaign"
    );
    let new_leader = leader.current_leader().await.unwrap();
    assert_ne!(new_leader, leader_id, "leadership did not move");
    assert_eq!(body["previous_leader"], format!("node-{leader_id}"));
    assert_eq!(body["leader"], format!("node-{new_leader}"));

    shutdown.cancel();
    for server in servers {
        server.await.unwrap();
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// A leader can't campaign itself out of office: the caller must ask the
/// voter that should take over.
#[tokio::test]
async fn electing_on_the_leader_is_refused() {
    let (app, shutdown, tok) =
        setup_with_role("cluster-admin", crate::sesame::types::ApiRole::Admin).await;
    let status = post_status(app, "/v1/cluster/elect", &tok, "").await;
    assert_eq!(status, StatusCode::CONFLICT);
    shutdown.cancel();
}

/// A forwarded hold makes the receiving node stop campaigning.
#[tokio::test]
async fn a_hold_request_holds_this_nodes_elections() {
    let nodes = council_of(1).await;
    let (token, plaintext) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(token);
    let (commands, _receiver) = mpsc::channel(4);
    let app = router(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(nodes[0].clone()),
        Some(store),
        None,
        None,
        None,
        None,
        0,
        None,
    );
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/cluster/elect")
                .header("authorization", format!("Bearer {plaintext}"))
                .header(super::nodes::ELECT_HOLD_HEADER, "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(nodes[0].elections_held());
    nodes[0].shutdown().await.unwrap();
}

/// Ending a paused upgrade is two council writes. One that doesn't commit
/// in time hasn't been refused: the answer is a 503 that says the outcome
/// is unknown, not a 409 that says the run can't be ended.
#[tokio::test(start_paused = true)]
async fn ending_an_upgrade_whose_write_times_out_answers_503_outcome_unknown() {
    let council = seeded_council("hung-archive").await;
    council.hang_writes();
    let aborted = crate::upgrade::types::ClusterUpgradeState {
        upgrade_id: "up-1".to_string(),
        target_version: "v0.2.0".parse().unwrap(),
        binaries: Vec::new(),
        parallel: 1,
        direction: crate::upgrade::types::UpgradeDirection::Upgrade,
        phase: crate::upgrade::types::ClusterUpgradePhase::Aborted {
            reason: "aborted by the operator".to_string(),
        },
        registry_address: String::new(),
        allow_downgrade: false,
        nodes: vec![],
    };
    let response = super::upgrade::archive_aborted_upgrade(&council, aborted)
        .await
        .unwrap_err();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("outcome unknown"), "{body}");
}

/// A follower's backstop for a forwarded token write must outlast what the
/// leader may spend on it: proving it leads, the council write, and the
/// wait for its own replica. Otherwise a slow but healthy leader commits a
/// token whose only copy of the secret the follower has already given up on.
#[test]
fn the_token_forward_backstop_outlasts_the_leaders_own_deadlines() {
    assert!(
        super::identity::LEADER_FORWARD_TIMEOUT
            > crate::council::node::LEADER_CONFIRMATION
                + crate::council::node::WRITE_TIMEOUT
                + super::identity::TOKEN_REPLICATION_WAIT
    );
}

/// GET `path` from `app` as `bearer`, and decode the JSON answer.
async fn get_rollouts(
    app: &Router,
    bearer: &str,
) -> (StatusCode, Vec<crate::bun::diagnostics::RolloutEvidence>) {
    let (status, body) = send_bounded(
        app.clone(),
        "GET",
        "/v1/diagnostics/rollouts",
        bearer,
        "",
        &[],
    )
    .await;
    let rollouts = if status == StatusCode::OK {
        serde_json::from_str(&body).unwrap()
    } else {
        Vec::new()
    };
    (status, rollouts)
}

/// #2240: the leader says whether each app's current spec has rolled out,
/// for `relish apply --wait`: not until a `RolloutReleased` names that
/// spec. An app nobody applied isn't listed, and a scoped token sees only
/// its own namespace.
#[tokio::test]
async fn the_leader_says_whether_each_apps_current_spec_rolled_out() {
    let council = seeded_council("rollouts-leader").await;
    let (admin, admin_key) = named_user_token("operator", crate::sesame::types::ApiRole::Admin);
    let scoped = crate::sesame::token::create_token(
        "shop-only",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["shop".to_string()]),
        },
        None,
    )
    .unwrap();
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin, scoped.token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let (status, body) = send_bounded(
        app.clone(),
        "POST",
        "/v1/apply",
        &admin_key,
        "[namespace.shop]\n[app.web]\nimage = 'web:v1'\n[app.cart]\nimage = 'cart:v1'\nnamespace = 'shop'\n",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, rollouts) = get_rollouts(&app, &admin_key).await;
    assert_eq!(status, StatusCode::OK);
    let seen: Vec<(&str, &str, bool)> = rollouts
        .iter()
        .map(|r| (r.namespace.as_str(), r.app.as_str(), r.rolled_out))
        .collect();
    // Sorted by namespace and name; `ghost` was never applied.
    assert_eq!(seen, [("default", "web", false), ("shop", "cart", false)]);

    let web = crate::meat::AppId::new("web", "default");
    let spec = council.desired_state().await.apps[&web].clone();
    assert_eq!(
        rollouts[0].fingerprint,
        crate::meat::deploy_types::rollout_fingerprint(&spec)
    );
    council
        .write(crate::council::types::RaftRequest::RolloutReleased {
            app_id: web,
            spec: Box::new(spec),
        })
        .await
        .unwrap();
    let (_, rollouts) = get_rollouts(&app, &admin_key).await;
    assert!(rollouts[0].rolled_out, "{rollouts:?}");
    assert!(!rollouts[1].rolled_out, "{rollouts:?}");

    let (status, rollouts) = get_rollouts(&app, &scoped.plaintext).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rollouts.len(), 1, "{rollouts:?}");
    assert_eq!(rollouts[0].app, "cart");
}

/// #2240: a follower forwards the rollouts read to the leader, marked so
/// the leader never forwards it again, and answers with the leader's list.
#[tokio::test]
async fn a_follower_forwards_the_rollouts_read_to_the_leader() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let leader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = leader_listener.local_addr().unwrap().port();
    let marked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&marked);
    let leader = axum::Router::new().route(
        "/v1/diagnostics/rollouts",
        axum::routing::get(move |headers: HeaderMap| {
            let seen = Arc::clone(&seen);
            async move {
                seen.store(
                    headers.contains_key(DESIRED_APPS_FORWARDED_HEADER)
                        && headers.contains_key(LEADER_FORWARDED_HEADER),
                    std::sync::atomic::Ordering::SeqCst,
                );
                Json(vec![crate::bun::diagnostics::RolloutEvidence {
                    app: "web".into(),
                    namespace: "default".into(),
                    fingerprint: "f".into(),
                    rolled_out: true,
                }])
            }
        }),
    );
    tokio::spawn(async move { axum::serve(leader_listener, leader).await.unwrap() });
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, leader_port).await;

    let (status, rollouts) = get_rollouts(&follower, &admin_key).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rollouts.len(), 1);
    assert!(rollouts[0].rolled_out);
    assert!(
        marked.load(std::sync::atomic::Ordering::SeqCst),
        "the forward carries both forwarded marks"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// A stand-in leader for the public-key read: a 503 "not ready" for
/// `shop`, a key for any other namespace. It counts the reads in `asked`
/// and checks each carries the forwarding mark and the caller's token.
async fn public_key_leader_stub(asked: Arc<std::sync::atomic::AtomicUsize>) -> u16 {
    let leader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = leader_listener.local_addr().unwrap().port();
    let leader = axum::Router::new().route(
        "/v1/secret/public-key",
        axum::routing::get(
            move |headers: HeaderMap,
                  axum::extract::Query(query): axum::extract::Query<
                std::collections::HashMap<String, String>,
            >| {
                let asked = Arc::clone(&asked);
                async move {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    assert!(headers.contains_key(LEADER_FORWARDED_HEADER));
                    assert!(headers.contains_key(axum::http::header::AUTHORIZATION));
                    match query.get("namespace").map(String::as_str) {
                        Some("shop") => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({
                                "error": "namespace shop's secret key isn't ready yet; retry",
                                "code": crate::sesame::types::SECRET_KEY_NOT_READY,
                            })),
                        )
                            .into_response(),
                        _ => Json(crate::sesame::types::SecretPublicKey {
                            public_key: "age1teamkey".into(),
                            generation: 0,
                        })
                        .into_response(),
                    }
                }
            },
        ),
    );
    tokio::spawn(async move { axum::serve(leader_listener, leader).await.unwrap() });
    leader_port
}

/// #3389: a read another node already forwarded, reaching a node that
/// can't confirm it leads, isn't forwarded again: a 503 whose code says the
/// leader is unavailable, which relish waits on, since an election is the
/// usual reason.
#[tokio::test]
async fn a_forwarded_key_read_reaching_a_non_leader_is_a_retryable_503() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let leader_port = public_key_leader_stub(Arc::clone(&asked)).await;
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, leader_port).await;

    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/secret/public-key?namespace=team",
        &admin_key,
        "",
        &[(LEADER_FORWARDED_HEADER, "1")],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(
        json["code"],
        crate::sesame::types::LEADER_UNAVAILABLE,
        "{json}"
    );
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #3389: a token scoped to other namespaces is refused by the node it
/// asks, before anything goes to the leader.
#[tokio::test]
async fn a_key_read_outside_the_tokens_namespaces_is_refused_before_any_forward() {
    let scoped = crate::sesame::token::create_token(
        "team-b-reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-b".into()]),
        },
        None,
    )
    .unwrap();
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let leader_port = public_key_leader_stub(Arc::clone(&asked)).await;
    let (follower, nodes) = follower_of_the_leader_api_on(scoped.token, None, leader_port).await;

    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/secret/public-key?namespace=team-a",
        &scoped.plaintext,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #3389: a follower that hasn't applied a namespace's commit yet knows
/// nothing of it, so its own answer would be the 404 for a namespace that
/// never opted in. It asks the leader instead, as the caller, and passes
/// the leader's answer on: the key, or the "not ready yet" 503 with its
/// code, which relish retries.
#[tokio::test]
async fn a_follower_asks_the_leader_for_a_namespace_key_it_lacks() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let leader_port = public_key_leader_stub(Arc::clone(&asked)).await;
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, leader_port).await;

    let (status, reply) = send_bounded(
        follower.clone(),
        "GET",
        "/v1/secret/public-key?namespace=shop",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert!(
        reply.contains(crate::sesame::types::SECRET_KEY_NOT_READY),
        "{reply}"
    );
    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/secret/public-key?namespace=team",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply.contains("age1teamkey"), "{reply}");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #2302: a 0.3.2 leader doesn't serve the rollouts read and answers 404.
/// A follower passes the 404 on, saying why, so relish sees what it would
/// see asking the old node itself, not a 503 that fails the whole look.
#[tokio::test]
async fn a_follower_passes_on_its_leaders_rollouts_404() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let leader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_port = leader_listener.local_addr().unwrap().port();
    // An old release's router: no rollouts route, so axum's empty 404.
    let leader = axum::Router::new();
    tokio::spawn(async move { axum::serve(leader_listener, leader).await.unwrap() });
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, leader_port).await;

    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/diagnostics/rollouts",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    assert!(reply.contains("may run an older release"), "{reply}");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #2240: a node with no council has no rollouts to report: an empty list,
/// so `relish apply --wait` goes by the instance count.
#[tokio::test]
async fn a_node_without_a_council_reports_no_rollouts() {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        None,
    )
    .await;
    let (status, rollouts) = get_rollouts(&app, &admin_key).await;
    assert_eq!(status, StatusCode::OK);
    assert!(rollouts.is_empty());
}

/// A node whose council member was never initialised or added, as on every
/// node past the council's size: its state machine is empty for ever, and
/// only the gossip `directory` knows the leader. Its router takes `token`.
async fn worker_outside_the_council(
    token: crate::sesame::types::ApiToken,
    leader_api: Option<std::net::SocketAddr>,
) -> (Router, Arc<crate::council::CouncilNode>) {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    let worker = Arc::new(
        crate::council::CouncilNode::new(
            9,
            crate::council::types::CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(9, InMemoryRaftRouter::new()),
            MemLogStore::new(),
            crate::council::state_machine::CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![token];
    let app = router(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(worker.clone()),
        Some(store),
        Some("internal".into()),
        None,
        None,
        None,
        1,
        None,
    );
    let leader = leader_api.map(|api| crate::mustard::message::LeaderHint {
        node_id: crate::meat::NodeId::new("node-1"),
        term: 1,
        recovery_epoch: 0,
        api_address: api,
        reporting_address: api,
    });
    let (_directory, directory) =
        tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory {
            leader,
            ..Default::default()
        });
    let app = app.layer(axum::Extension(LeaderDirectory(directory)));
    (app, worker)
}

/// A node outside the council (Raft id 9, in no membership) whose API state
/// holds `directory`, set the way `bun` sets it: the only thing that tells
/// such a node who leads.
async fn worker_with_directory(
    token: crate::sesame::types::ApiToken,
    directory: tokio::sync::watch::Receiver<crate::mustard::directory::NodeDirectory>,
) -> (Router, Arc<crate::council::CouncilNode>) {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    let worker = Arc::new(
        crate::council::CouncilNode::new(
            9,
            crate::council::types::CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(9, InMemoryRaftRouter::new()),
            MemLogStore::new(),
            crate::council::state_machine::CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![token];
    let mut state = api_state(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(worker.clone()),
        Some(store),
        Some("internal".into()),
        None,
        None,
        None,
        None,
        1,
        None,
        None,
        None,
        "default".to_string(),
        None,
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
    );
    state.directory = Some(directory);
    (router_from_state(state, None), worker)
}

/// A directory whose leader hint names `node` at `api`, in `term`.
fn directory_naming(
    node: &str,
    api: std::net::SocketAddr,
    term: u64,
) -> crate::mustard::directory::NodeDirectory {
    crate::mustard::directory::NodeDirectory {
        leader: Some(crate::mustard::message::LeaderHint {
            node_id: crate::meat::NodeId::new(node),
            term,
            recovery_epoch: 0,
            api_address: api,
            reporting_address: api,
        }),
        ..Default::default()
    }
}

/// #3487: a node with no council seat knows the leader from gossip alone, and
/// gossip lags an election. While its directory still names the old leader,
/// a write through it goes to a node that can no longer commit it. That node
/// must refuse and the worker must pass the refusal on: the write is never
/// reported as done, and it's in nobody's state. Once the directory names
/// the new leader, the same write lands there.
#[tokio::test]
async fn a_write_through_a_node_whose_directory_names_the_old_leader_is_refused_until_it_names_the_new_one()
 {
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (nodes, network) = council_and_network(3).await;
    let mut apis = Vec::new();
    for node in &nodes {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        apis.push(listener.local_addr().unwrap());
        let app = router_over(node.clone(), admin.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    }
    let (gossip, directory) = tokio::sync::watch::channel(directory_naming("node-1", apis[0], 1));
    let (worker, worker_council) = worker_with_directory(admin, directory).await;
    let apply = |namespace: &'static str| {
        let (worker, key) = (worker.clone(), admin_key.clone());
        async move {
            let body = format!("[namespace.{namespace}]\nmax_apps = 5\n");
            send_bounded(worker, "POST", "/v1/apply", &key, &body, &[]).await
        }
    };
    let holds = |node: &Arc<crate::council::CouncilNode>, namespace: &'static str| {
        let node = node.clone();
        async move {
            node.desired_state()
                .await
                .namespaces
                .contains_key(namespace)
        }
    };

    // The directory is right: the write lands on node 1.
    let (status, reply) = apply("before").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(holds(&nodes[0], "before").await, "node 1 committed it");

    // Node 1 loses its followers, which elect one of themselves. Gossip
    // hasn't caught up: the worker's directory still names node 1, which
    // still names itself and can't confirm it. It refuses what the worker
    // forwards.
    network.partition(1, 2).await;
    network.partition(1, 3).await;
    nodes[0].cap_leader_confirmation(std::time::Duration::from_millis(300));
    let new_leader = tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        loop {
            for index in [1, 2] {
                if nodes[index].is_leader().await {
                    return index;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("nodes 2 and 3 elect a leader");
    let (status, reply) = apply("cut-off").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert!(
        reply.contains("already forwarded to this node, which can't confirm it leads"),
        "the old leader's own refusal reaches the caller: {reply}"
    );

    // The partition heals and node 1 follows the new leader. The worker's
    // request arrives marked as forwarded, so node 1 doesn't pass it on a
    // second time: it refuses again, and says the election is why.
    network.heal().await;
    let new_leader_id = new_leader as u64 + 1;
    tokio::time::timeout(crate::council::ELECTION_HANG_GUARD, async {
        while nodes[0].current_leader().await != Some(new_leader_id) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("node 1 follows the new leader");
    let (status, reply) = apply("stale").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert!(
        reply.contains("already forwarded to this node"),
        "the old leader's own refusal reaches the caller: {reply}"
    );
    for node in &nodes {
        for refused in ["cut-off", "stale"] {
            assert!(
                !holds(node, refused).await,
                "a refused write is in nobody's state: {refused}"
            );
        }
    }

    // Gossip catches up, and the same kind of write lands on the new leader.
    let term = nodes[new_leader].metrics().borrow().current_term;
    gossip
        .send(directory_naming(
            &format!("node-{new_leader_id}"),
            apis[new_leader],
            term,
        ))
        .unwrap();
    let (status, reply) = apply("after").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(holds(&nodes[new_leader], "after").await);

    worker_council.shutdown().await.unwrap();
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// A node outside the council whose directory names a fake leader that
/// records every request and answers 202. Returns the worker's router and
/// council, and what the leader has seen.
async fn worker_of_a_recording_leader(
    token: crate::sesame::types::ApiToken,
) -> (
    Router,
    Arc<crate::council::CouncilNode>,
    Arc<tokio::sync::Mutex<Vec<SeenAtLeader>>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader = listener.local_addr().unwrap();
    let seen = serve_recording_leader(listener);
    // A test may drop the sender: the receiver keeps the last value.
    let (_gossip, directory) = tokio::sync::watch::channel(directory_naming("node-1", leader, 1));
    let (worker, council) = worker_with_directory(token, directory).await;
    (worker, council, seen)
}

/// #3487: a node with no council seat holds an empty copy of the council's
/// state, and used to answer these reads from it: no apps, no policies, no
/// leases, each with a 200. Every [`seatless::SeatlessRead::Forwards`] row
/// now goes to the leader with the caller's own token, never the node's, so
/// the leader decides what the caller may see.
#[tokio::test]
async fn a_node_with_no_council_seat_forwards_council_reads_with_the_callers_token() {
    let (reader, reader_key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (worker, council, seen) = worker_of_a_recording_leader(reader).await;

    let forwards: Vec<String> = seatless::SEATLESS_READS
        .iter()
        .filter(|(_, read)| *read == seatless::SeatlessRead::Forwards)
        .map(|(path, _)| path.replace("{id}", "7"))
        .collect();
    assert!(
        forwards.iter().all(|path| !path.contains('{')),
        "a forwarded route has a parameter this test doesn't fill in: {forwards:?}"
    );
    for path in &forwards {
        let asked = format!("{path}?namespace=default");
        let (status, reply) =
            send_bounded(worker.clone(), "GET", &asked, &reader_key, "", &[]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "GET {asked}: {reply}");
        assert!(reply.contains("recorded by the leader"), "{path}: {reply}");
    }
    let seen_now = seen.lock().await.clone();
    assert_eq!(
        seen_now
            .iter()
            .map(|(path, ..)| path.clone())
            .collect::<Vec<_>>(),
        forwards
            .iter()
            .map(|path| format!("{path}?namespace=default"))
            .collect::<Vec<_>>(),
        "each read reaches the leader once, with its query"
    );
    assert!(
        seen_now.iter().all(|(_, bearer, marked, _)| *marked
            && bearer.as_deref() == Some(format!("Bearer {reader_key}").as_str())),
        "each forward carries the caller's token and the forwarded mark: {seen_now:?}"
    );

    // The node relay passes a request on for a person and asks for this
    // node's own answer: it gets that, and the leader isn't asked.
    let (status, reply) = send_bounded(
        worker.clone(),
        "GET",
        "/v1/policies",
        &reader_key,
        "",
        &[(FORWARDED_FOR_USER_HEADER, "1")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // A read another node already forwarded here isn't forwarded again.
    let (status, reply) = send_bounded(
        worker.clone(),
        "GET",
        "/v1/policies",
        &reader_key,
        "",
        &[
            (FORWARDED_FOR_USER_HEADER, "1"),
            (LEADER_FORWARDED_HEADER, "1"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(seen.lock().await.len(), forwards.len(), "nothing more");
    council.shutdown().await.unwrap();
}

/// #3487: a node with no council seat that knows no leader says so. It used
/// to answer 200 with nothing, which a caller can't tell from a cluster
/// that has nothing.
#[tokio::test]
async fn a_node_with_no_council_seat_and_no_leader_refuses_council_reads() {
    let (reader, reader_key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (_gossip, directory) =
        tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
    let (worker, council) = worker_with_directory(reader, directory).await;
    for path in [
        "/v1/apps",
        "/v1/policies",
        "/v1/leases",
        "/v1/cluster/nodes",
    ] {
        let (status, reply) = send_bounded(worker.clone(), "GET", path, &reader_key, "", &[]).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "GET {path}: {reply}"
        );
        assert!(reply.contains("no cluster leader known yet"), "{reply}");
    }
    council.shutdown().await.unwrap();
}

/// A node with a seat answers council reads from its own copy, as before:
/// the leader's router, asked directly, sends nothing anywhere.
#[tokio::test]
async fn a_node_with_a_council_seat_answers_council_reads_itself() {
    let (reader, reader_key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let nodes = council_of(3).await;
    for node in &nodes[..2] {
        let app = router_over(node.clone(), reader.clone());
        for path in ["/v1/policies", "/v1/leases", "/v1/proposals"] {
            let (status, reply) =
                send_bounded(app.clone(), "GET", path, &reader_key, "", &[]).await;
            assert_eq!(status, StatusCode::OK, "GET {path}: {reply}");
        }
    }
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #3487: these writes check the request against the council's state before
/// they forward it: is there such a run, such a deploy, such a lease. A node
/// with no council seat holds none of it, and answered 404 for what the
/// leader holds. It now forwards first, as the caller, and the leader
/// checks.
#[tokio::test]
async fn a_node_with_no_council_seat_forwards_writes_it_cant_check_itself() {
    let (deployer, deployer_key) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let (worker, council, seen) = worker_of_a_recording_leader(deployer).await;

    let calls: [(&str, &str, &[(&str, &str)]); 3] = [
        (
            "/v1/jobs/runs/7/replay",
            r#"{"acknowledged":true,"node":"n9","grant_digest":"none"}"#,
            &[],
        ),
        ("/v1/deploys/operations/deploy-7/cancel", "", &[]),
        (
            "/v1/apply",
            "[app.web]\nimage = \"x:1\"\n",
            &[("x-reliaburger-test-lease", "lease-7")],
        ),
    ];
    for (path, body, headers) in calls {
        let (status, reply) =
            send_bounded(worker.clone(), "POST", path, &deployer_key, body, headers).await;
        assert_eq!(status, StatusCode::ACCEPTED, "POST {path}: {reply}");
    }
    let seen = seen.lock().await.clone();
    assert_eq!(
        seen.iter()
            .map(|(path, ..)| path.as_str())
            .collect::<Vec<_>>(),
        calls.map(|(path, ..)| path)
    );
    assert!(
        seen.iter().all(|(_, bearer, marked, _)| *marked
            && bearer.as_deref() == Some(format!("Bearer {deployer_key}").as_str())),
        "each forward carries the caller's token and the forwarded mark: {seen:?}"
    );
    council.shutdown().await.unwrap();
}

/// A failover of `default/db` from node-1 to node-2, completed.
fn a_completed_failover() -> crate::moves::MoveRecord {
    crate::moves::MoveRecord {
        id: crate::moves::MoveId(7),
        replica: crate::moves::Replica {
            app: crate::meat::AppId::new("db", "default"),
            ordinal: 0,
        },
        source: crate::meat::NodeId::new("node-1"),
        target: crate::meat::NodeId::new("node-2"),
        mode: crate::moves::MoveMode::Failover,
        epoch: 1,
        spec_fingerprint: String::new(),
        phase: crate::moves::MovePhase::Completed,
        carries_volumes: true,
        volumes: vec!["/data".into()],
        sized_volumes: false,
        requested_by: "leader".into(),
        cause: crate::moves::MoveCause::default(),
        requested_at_unix_ms: 1_000,
        changed_at_unix_ms: 2_000,
        imported_bytes: 0,
        imported_entries: 0,
        transfer: None,
        reason: None,
        stopped_in: None,
        failover: None,
        restore: None,
    }
}

/// #3367 review: a node outside the council has no moves of its own, so it
/// answered an empty list, and a restore asked through it saw no failover
/// and took the old home's stale archive. The listing is the leader's,
/// whichever node is asked.
#[tokio::test]
async fn a_node_outside_the_council_answers_the_leaders_moves() {
    let marked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&marked);
    let leader = Router::new().route(
        "/v1/moves",
        axum::routing::get(move |headers: HeaderMap| {
            seen.store(
                headers.contains_key(DESIRED_APPS_FORWARDED_HEADER)
                    && headers.contains_key(LEADER_FORWARDED_HEADER),
                std::sync::atomic::Ordering::SeqCst,
            );
            async {
                Json(crate::moves::MoveListing {
                    moves: vec![a_completed_failover()],
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let (reader, key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, worker) = worker_outside_the_council(reader, Some(address)).await;

    let (status, reply) = send_bounded(app, "GET", "/v1/moves", &key, "", &[]).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let listing: crate::moves::MoveListing = serde_json::from_str(&reply).unwrap();
    assert_eq!(listing.moves, [a_completed_failover()]);
    assert!(
        marked.load(std::sync::atomic::Ordering::SeqCst),
        "the forward carries both forwarded marks"
    );
    worker.shutdown().await.unwrap();
}

/// #3461: the leader answers a forwarded read whole, since it carries the
/// node's own token. So the node that was asked filters for its caller:
/// through a worker too, a scoped token reads only its own apps' moves, and
/// not what a restore's reason says about the backup store.
#[tokio::test]
async fn a_node_outside_the_council_filters_the_leaders_moves_for_a_scoped_token() {
    let named = |name: &str, namespace: &str, mode| crate::moves::MoveRecord {
        replica: crate::moves::Replica {
            app: crate::meat::AppId::new(name, namespace),
            ordinal: 0,
        },
        mode,
        reason: Some("could not list s3://cluster-backups".into()),
        ..a_completed_failover()
    };
    use crate::moves::MoveMode::{Failover, Restore};
    let moves = vec![
        named("web", "team-b", Failover),
        named("db", "team-a", Restore),
    ];
    let leader = Router::new().route(
        "/v1/moves",
        axum::routing::get(move || async move { Json(crate::moves::MoveListing { moves }) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let scoped = crate::sesame::token::create_token(
        "team-a",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            namespaces: Some(vec!["team-a".into()]),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let (app, worker) = worker_outside_the_council(scoped.token, Some(address)).await;

    let (status, reply) = send_bounded(app, "GET", "/v1/moves", &scoped.plaintext, "", &[]).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let listing: crate::moves::MoveListing = serde_json::from_str(&reply).unwrap();
    let [only] = listing.moves.as_slice() else {
        panic!("only team-a's move: {reply}");
    };
    assert_eq!(only.replica.app, crate::meat::AppId::new("db", "team-a"));
    assert!(!reply.contains("cluster-backups"), "{reply}");
    worker.shutdown().await.unwrap();
}

/// #3367 review: with no leader to ask, the moves are unknown, which is not
/// the same as none. Nor does a node answer from its own state a read that
/// another node sent it as the leader.
#[tokio::test]
async fn the_moves_are_a_503_when_no_leader_can_answer() {
    let (reader, key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (app, worker) = worker_outside_the_council(reader, None).await;
    let (status, reply) = send_bounded(app.clone(), "GET", "/v1/moves", &key, "", &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    let (status, reply) = send_bounded(
        app,
        "GET",
        "/v1/moves",
        &key,
        "",
        &[(DESIRED_APPS_FORWARDED_HEADER, "1")],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert!(reply.contains("named the leader but isn't"), "{reply}");
    worker.shutdown().await.unwrap();
}

/// A leader answers its moves itself, and a node with no council has none.
#[tokio::test]
async fn a_leader_and_a_standalone_node_answer_the_moves_themselves() {
    let council = seeded_council("moves-listing").await;
    for council in [Some(council.clone()), None] {
        let (reader, key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
        let (app, shutdown) = setup_with_auth_leases_events_and_council(
            vec![reader],
            None,
            crate::bun::readiness::ReadinessTracker::new(),
            crate::bun::capabilities::StaticCapabilities::default(),
            None,
            None,
            council,
        )
        .await;
        let (status, reply) = send_bounded(app, "GET", "/v1/moves", &key, "", &[]).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let listing: crate::moves::MoveListing = serde_json::from_str(&reply).unwrap();
        assert!(listing.moves.is_empty(), "{reply}");
        shutdown.cancel();
    }
    council.shutdown().await.unwrap();
}

/// A follower of a stub leader whose API is `leader`, and an admin's key.
async fn follower_of_a_stub_leader(
    leader: Router,
) -> (Router, String, Vec<Arc<crate::council::CouncilNode>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let (follower, nodes) = follower_of_the_leader_api_on(admin, None, port).await;
    (follower, admin_key, nodes)
}

/// #1322: a leader that doesn't serve the spec read (an older release
/// during a rolling upgrade) answers an empty 404. The follower passes the
/// 404 on and says why, rather than claiming the app doesn't exist.
#[tokio::test]
async fn a_follower_says_when_its_leader_does_not_serve_spec_reads() {
    let (follower, admin_key, nodes) = follower_of_a_stub_leader(Router::new()).await;
    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/apps/web/default/spec",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    assert!(
        reply.contains("the leader doesn't serve spec reads; it may run an older release"),
        "{reply}"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #1322: a leader that has no such app answers a 404 with a reason, and
/// the follower passes the 404 on.
#[tokio::test]
async fn a_follower_passes_on_its_leaders_spec_read_404() {
    let leader = Router::new().route(
        "/v1/apps/{app}/{namespace}/spec",
        axum::routing::get(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "no app \"web\" in namespace \"default\"" })),
            )
        }),
    );
    let (follower, admin_key, nodes) = follower_of_a_stub_leader(leader).await;
    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/apps/web/default/spec",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    assert!(
        reply.contains(r#"no app \"web\" in namespace \"default\""#),
        "{reply}"
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #2857: strictest wins. A follower set to `spec_redaction = "all"`
/// passing on a leader's answer made in the default mode hides the plain
/// config the leader showed, and says which mode it applied.
#[tokio::test]
async fn a_strict_follower_hides_plain_config_its_lenient_leader_showed() {
    let config = crate::config::Config::parse(
        "[app.web]\nimage = 'web:v1'\n[app.web.env]\nPOOL_SIZE = '5'\nDB_PASSWORD = 'hunter2'\n",
    )
    .unwrap();
    let id = crate::meat::AppId::new("web", "default");
    let mut desired = crate::council::types::DesiredState::default();
    desired.apps.insert(id.clone(), config.app["web"].clone());
    let lenient = crate::bun::spec_read::app_spec_view(
        &desired,
        &id,
        crate::bun::spec_read::SpecRedaction::Secrets,
    )
    .unwrap();
    assert_eq!(
        lenient.spec.env["POOL_SIZE"],
        crate::config::EnvValue::Plain("5".into())
    );
    let leader = Router::new().route(
        "/v1/apps/{app}/{namespace}/spec",
        axum::routing::get(move || {
            let lenient = lenient.clone();
            async move { Json(lenient) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let (admin, admin_key) = a_user_token(crate::sesame::types::ApiRole::Admin);
    let nodes = three_council_nodes().await;
    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![admin];
    let follower = router_with_upgrade(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(nodes[1].clone()),
        Some(store),
        Some("internal".into()),
        None,
        None,
        None,
        None,
        port,
        None,
        None,
        None,
        "default".to_string(),
        None,
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        crate::bun::capabilities::StaticCapabilities {
            spec_redaction: crate::bun::spec_read::SpecRedaction::All,
            ..Default::default()
        },
        crate::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        None,
    );

    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/apps/web/default/spec",
        &admin_key,
        "",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let view: crate::bun::spec_read::AppSpecView = serde_json::from_str(&reply).unwrap();
    assert_eq!(view.mode, crate::bun::spec_read::SpecRedaction::All);
    assert_eq!(
        view.spec.env["POOL_SIZE"],
        crate::config::EnvValue::Plain(crate::redact::REDACTED.into())
    );
    assert_eq!(
        view.reasons["spec.env.POOL_SIZE"],
        crate::bun::spec_read::RedactionReason::Strict
    );
    assert!(!reply.contains("hunter2"), "{reply}");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

// --- The appliance console's kill mode (#2151) ---

/// A one-node cluster for the console's kill mode: a seeded council, two
/// running replicas of `web` on `node-1`, a server test policy that allows
/// workload faults, and the tokens the tests play with.
struct ConsoleNode {
    app: Router,
    shutdown: CancellationToken,
    /// The console token, derived from the node's service token.
    console: String,
    admin: String,
    reader: String,
    /// The process both replicas report as theirs, which a kill signals.
    process: Option<std::process::Child>,
    /// The node's event ring, where the audit records land.
    events: Arc<RwLock<crate::bun::events::EventStore>>,
}

impl Drop for ConsoleNode {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(process) = self.process.as_mut() {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// The instance the tests shoot at, as MockGrill names it.
const CONSOLE_TARGET: &str = "default__web-0";

async fn console_node(tag: &str) -> ConsoleNode {
    console_node_on(seeded_council(tag).await, "node-1", 9117).await
}

/// [`console_node`] on `council`, named `node_name`, finding other nodes'
/// APIs on `api_port`.
async fn console_node_on(
    council: Arc<crate::council::CouncilNode>,
    node_name: &str,
    api_port: u16,
) -> ConsoleNode {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let process = std::process::Command::new("sleep")
        .arg("300")
        .spawn()
        .unwrap();
    let grill = MockGrill::new();
    grill.set_pid(process.id());
    let mut agent = BunAgent::new(
        grill,
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    tokio::spawn(async move {
        agent.run().await;
    });
    let (events, mut deployed) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config: crate::config::Config::parse(
                // No `port`: the console kills instances, and an app with one
                // would wait for it to accept before it's ready (#634).
                "[app.web]\nimage = \"web:v1\"\nreplicas = 2\n",
            )
            .unwrap(),
            events,
        })
        .await
        .unwrap();
    while deployed.recv().await.is_some() {}

    let service = crate::sesame::token::derive_service_token(&[7u8; 32]).unwrap();
    let console = crate::sesame::token::derive_console_token(&service).unwrap();
    let (admin_token, admin) =
        named_user_token("console-admin", crate::sesame::types::ApiRole::Admin);
    let (reader_token, reader) =
        named_user_token("console-reader", crate::sesame::types::ApiRole::ReadOnly);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![admin_token, reader_token];
    let events = Arc::new(RwLock::new(crate::bun::events::EventStore::new()));
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        Some(store),
        Some(service),
        None,
        None,
        None,
        None,
        api_port,
        Some(Arc::clone(&events)),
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
        workload_fault_static_capabilities(),
        crate::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        None,
    );
    ConsoleNode {
        app,
        shutdown,
        console,
        admin,
        reader,
        process: Some(process),
        events,
    }
}

/// One change to a request, for the tables of widening attempts.
type ChangeRequest = fn(&mut crate::smoker::types::FaultRequest);

/// The kill the console sends for an invader: `relish fault kill
/// --instance` for one instance on this node.
fn console_kill() -> crate::smoker::types::FaultRequest {
    crate::relish::fault::instance_kill_request(
        "web",
        "default",
        CONSOLE_TARGET,
        "node-1",
        "shot down in the invaders game",
    )
}

impl ConsoleNode {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        bearer: &str,
        body: String,
    ) -> (StatusCode, serde_json::Value) {
        let response = self
            .app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", format!("Bearer {bearer}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).to_string();
        let value = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
        (status, value)
    }

    async fn set_kill_mode(&self, on: bool) {
        let (status, body) = self
            .call(
                "POST",
                "/v1/os/settings",
                &self.admin,
                serde_json::json!({ "console_chaos": on }).to_string(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn kill_mode(&self, bearer: &str) -> bool {
        let (status, body) = self
            .call("GET", "/v1/os/settings", bearer, String::new())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["console_chaos"].as_bool().unwrap()
    }

    async fn console_fault(
        &self,
        request: &crate::smoker::types::FaultRequest,
    ) -> (StatusCode, serde_json::Value) {
        self.call(
            "POST",
            "/v1/fault",
            &self.console,
            serde_json::to_string(request).unwrap(),
        )
        .await
    }
}

#[test]
fn the_console_may_send_exactly_one_shape_of_fault() {
    use super::faults::console_kill_refusal;
    use crate::smoker::types::FaultType;

    let node = Some("node-1");
    assert_eq!(console_kill_refusal(&console_kill(), node), None);
    let refused = |change: ChangeRequest| {
        let mut request = console_kill();
        change(&mut request);
        console_kill_refusal(&request, node)
    };
    assert!(refused(|r| r.fault_type = FaultType::Kill { count: 0 }).is_some());
    assert!(refused(|r| r.fault_type = FaultType::Kill { count: 2 }).is_some());
    assert!(refused(|r| r.fault_type = FaultType::Pause).is_some());
    assert!(refused(|r| r.fault_type = FaultType::DnsNxdomain).is_some());
    assert!(refused(|r| r.duration = std::time::Duration::from_secs(60)).is_some());
    assert!(refused(|r| r.target_instance = None).is_some());
    assert!(refused(|r| r.target_instance = Some(String::new())).is_some());
    assert!(refused(|r| r.task_index = Some(0)).is_some());
    assert!(refused(|r| r.target_node = None).is_some());
    assert!(refused(|r| r.target_node = Some("node-2".into())).is_some());
    assert!(refused(|r| r.include_leader = true).is_some());
    assert!(refused(|r| r.override_safety = true).is_some());
    assert!(
        console_kill_refusal(&console_kill(), None).is_some(),
        "a node with no name can't tell its own instances"
    );
}

/// Kill mode is off until a cluster admin turns it on: the console's
/// kill is refused, and nothing is killed.
#[tokio::test]
async fn the_console_cant_kill_while_kill_mode_is_off() {
    let node = console_node("console-off").await;
    assert!(!node.kill_mode(&node.console).await, "off by default");
    let (status, body) = node.console_fault(&console_kill()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("kill mode is off"), "{body}");

    node.set_kill_mode(true).await;
    node.set_kill_mode(false).await;
    let (status, body) = node.console_fault(&console_kill()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "turned off again: {body}");
}

/// Only an unscoped cluster admin changes the setting; anyone, the
/// console included, reads it.
#[tokio::test]
async fn an_admin_turns_kill_mode_on_and_the_console_reads_it() {
    let node = console_node("console-settings").await;
    let on = serde_json::json!({ "console_chaos": true }).to_string();
    for bearer in [&node.console, &node.reader] {
        let (status, _) = node
            .call("POST", "/v1/os/settings", bearer, on.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert!(!node.kill_mode(&node.admin).await);

    node.set_kill_mode(true).await;
    assert!(node.kill_mode(&node.console).await);
    assert!(node.kill_mode(&node.reader).await);

    let (status, _) = node
        .call(
            "POST",
            "/v1/os/settings",
            &node.admin,
            r#"{"console_choas": true}"#.to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a misspelt key");
    assert!(node.kill_mode(&node.console).await, "left as it was");
}

/// In kill mode the console's kill runs the ordinary fault path: Smoker
/// kills the instance and the fault is the console's.
#[tokio::test]
async fn the_console_kills_one_instance_in_kill_mode() {
    let node = console_node("console-kill").await;
    node.set_kill_mode(true).await;
    let (status, body) = node.console_fault(&console_kill()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary: crate::smoker::types::FaultSummary = serde_json::from_value(body).unwrap();
    assert_eq!(summary.injected_by, crate::sesame::auth::CONSOLE_PRINCIPAL);
    assert_eq!(summary.target_instance.as_deref(), Some(CONSOLE_TARGET));
    let recorded = node.events.read().await.recent(10, None, None);
    let injected = recorded
        .iter()
        .find(|event| event.action.as_deref() == Some("fault.injected"))
        .expect("the kill is audited");
    assert!(
        injected
            .principal
            .as_deref()
            .is_some_and(|principal| principal.contains(crate::sesame::auth::CONSOLE_PRINCIPAL)),
        "{injected:?}"
    );
    let mut node = node;
    let process = node.process.as_mut().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while process.try_wait().unwrap().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the instance's process outlived its kill"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Kill mode lets the console send one shape of request, and nothing
/// wider: every other fault, node, flag or route is still refused.
#[tokio::test]
async fn kill_mode_doesnt_widen_what_the_console_may_do() {
    use crate::smoker::types::FaultType;

    let node = console_node("console-widen").await;
    node.set_kill_mode(true).await;
    let widened: Vec<(&str, &str, ChangeRequest)> = vec![
        (
            "a counted kill",
            "the console only kills one instance at a time",
            |r| r.fault_type = FaultType::Kill { count: 2 },
        ),
        (
            "a kill of every replica",
            "the console only kills one instance at a time",
            |r| r.fault_type = FaultType::Kill { count: 0 },
        ),
        (
            "another fault type",
            "the console only kills one instance at a time",
            |r| r.fault_type = FaultType::Pause,
        ),
        (
            "a network fault",
            "the console only kills one instance at a time",
            |r| r.fault_type = FaultType::DnsNxdomain,
        ),
        (
            "a node fault",
            "the console only kills one instance at a time",
            |r| {
                r.fault_type = FaultType::NodeKill {
                    kill_containers: true,
                };
                r.target_service = String::new();
            },
        ),
        (
            "a lasting fault",
            "the console only kills one instance at a time",
            |r| r.duration = std::time::Duration::from_secs(600),
        ),
        (
            "another node",
            "the console only kills instances on its own node",
            |r| r.target_node = Some("node-2".into()),
        ),
        (
            "no node",
            "the console only kills instances on its own node",
            |r| r.target_node = None,
        ),
        ("no instance", "must name its instance", |r| {
            r.target_instance = None
        }),
        ("a task index", "not job tasks", |r| r.task_index = Some(0)),
        // Routing would read a bare number as a job's task index.
        (
            "a number as the instance",
            "the console only kills running instances of",
            |r| r.target_instance = Some("0".into()),
        ),
        (
            "an instance that doesn't run here",
            "the console only kills running instances of",
            |r| r.target_instance = Some("default__web-9".into()),
        ),
        (
            "an instance of another app",
            "the console only kills running instances of",
            |r| r.target_service = "api".into(),
        ),
        (
            "an instance in another namespace",
            "the console only kills running instances of",
            |r| r.namespace = Some("team-b".into()),
        ),
        ("the leader", "can't override Smoker's safety rails", |r| {
            r.include_leader = true
        }),
        (
            "a safety override",
            "can't override Smoker's safety rails",
            |r| r.override_safety = true,
        ),
    ];
    for (what, refusal, change) in widened {
        let mut request = console_kill();
        change(&mut request);
        let (status, body) = node.console_fault(&request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {body}");
        assert!(body.to_string().contains(refusal), "{what}: {body}");
    }

    // Other mutating routes stay closed to the read-only console.
    let (status, _) = node
        .call("DELETE", "/v1/fault", &node.console, String::new())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "clearing faults");
    let (status, _) = node
        .call(
            "POST",
            "/v1/os/settings",
            &node.console,
            serde_json::json!({ "console_chaos": false }).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "changing the setting");

    // The elevation lasts one request: the next is read-only again.
    let (status, body) = node.console_fault(&console_kill()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = node
        .call("DELETE", "/v1/fault", &node.console, String::new())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "still read-only afterwards");
}

/// A standalone node has no council to hold the setting, so it reads kill
/// mode as off and refuses the console's kill.
#[tokio::test]
async fn a_standalone_node_reads_kill_mode_as_off() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(4);
    let service = crate::sesame::token::derive_service_token(&[7u8; 32]).unwrap();
    let console = crate::sesame::token::derive_console_token(&service).unwrap();
    let app = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(service),
        None,
        None,
        None,
        9117,
        None,
    );
    let node = ConsoleNode {
        app,
        shutdown: CancellationToken::new(),
        console: console.clone(),
        admin: String::new(),
        reader: String::new(),
        process: None,
        events: Arc::new(RwLock::new(crate::bun::events::EventStore::new())),
    };
    assert!(!node.kill_mode(&console).await);
    let (status, body) = node.console_fault(&console_kill()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// Two kills in quick succession of a two-replica app: the first leaves
/// its instance reading `running` until the agent's sweep, but the rail
/// counts it as gone, so the second is refused and one replica survives.
/// The same holds from the CLI, through a person's token.
#[tokio::test]
async fn two_quick_kills_cant_take_the_last_replica() {
    let node = console_node("console-race").await;
    node.set_kill_mode(true).await;
    let (status, body) = node.console_fault(&console_kill()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut second = console_kill();
    second.target_instance = Some("default__web-1".into());
    let (status, body) = node.console_fault(&second).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("replica"), "{body}");

    let (status, body) = node
        .call(
            "POST",
            "/v1/fault",
            &node.admin,
            serde_json::to_string(&second).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "from the CLI: {body}");
}

/// Node 2 of three council nodes led by node 1, with a stub of the leader's
/// API on a port of its own. Node 2's replica holds no cluster state, so it
/// asks the leader for the setting.
async fn console_follower(leader: Router) -> (ConsoleNode, Vec<Arc<crate::council::CouncilNode>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let nodes = three_council_nodes().await;
    let node = console_node_on(Arc::clone(&nodes[1]), "node-2", port).await;
    (node, nodes)
}

/// A node whose replica holds nothing reads kill mode from the leader,
/// asking for the leader's own replica (`?local=true`), and admits the
/// console's kill on the leader's word.
#[tokio::test]
async fn a_node_without_the_clusters_state_reads_kill_mode_from_the_leader() {
    let asked: Arc<tokio::sync::Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&asked);
    let leader = Router::new().route(
        "/v1/os/settings",
        axum::routing::get(move |uri: axum::http::Uri| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().await.push(uri.to_string());
                Json(serde_json::json!({ "console_chaos": true }))
            }
        }),
    );
    let (node, councils) = console_follower(leader).await;
    assert!(node.kill_mode(&node.console).await);
    let mut kill = console_kill();
    kill.target_node = Some("node-2".into());
    let (status, body) = node.console_fault(&kill).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let asked = asked.lock().await.clone();
    assert!(!asked.is_empty());
    assert!(
        asked.iter().all(|uri| uri == "/v1/os/settings?local=true"),
        "{asked:?}"
    );
    for council in councils {
        council.shutdown().await.unwrap();
    }
}

/// When the leader can't answer, kill mode is off: the read fails, and
/// the console's kill is refused, saying why.
#[tokio::test]
async fn an_unreachable_leader_means_kill_mode_is_off() {
    let leader = Router::new().route(
        "/v1/os/settings",
        axum::routing::get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
    );
    let (node, councils) = console_follower(leader).await;
    let (status, _) = node
        .call("GET", "/v1/os/settings", &node.console, String::new())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let mut kill = console_kill();
    kill.target_node = Some("node-2".into());
    let (status, body) = node.console_fault(&kill).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.to_string()
            .contains("can't read the cluster's [appliance] settings"),
        "{body}"
    );
    for council in councils {
        council.shutdown().await.unwrap();
    }
}

/// A router in front of a real agent whose volumes live in `volumes_dir`,
/// and a Deployer token scoped to namespace `prod`.
async fn volume_router(volumes_dir: &std::path::Path) -> (Router, String, CancellationToken) {
    let created = crate::sesame::token::create_token(
        "prod-deployer",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["prod".to_string()]),
        },
        None,
    )
    .unwrap();
    let store = crate::sesame::auth::new_token_store();
    store.write().await.push(created.token);
    let fixture = volume_router_with(volumes_dir, None, Some(store)).await;
    (fixture.router, created.plaintext, fixture.shutdown)
}

/// The router and agent [`volume_router`] builds, with the event ring that
/// holds its audit records.
struct VolumeFixture {
    router: Router,
    events: Arc<RwLock<crate::bun::events::EventStore>>,
    shutdown: CancellationToken,
}

/// A router over a real agent whose managed volumes live in `volumes_dir`,
/// with an optional council (for `[permission]` blocks) and token store.
async fn volume_router_with(
    volumes_dir: &std::path::Path,
    council: Option<Arc<crate::council::CouncilNode>>,
    store: Option<crate::sesame::auth::TokenStore>,
) -> VolumeFixture {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let mut agent = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    agent.set_volumes_dir(volumes_dir.to_path_buf());
    tokio::spawn(async move {
        agent.run().await;
    });
    let events = Arc::new(RwLock::new(crate::bun::events::EventStore::new()));
    let router = router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        council,
        store,
        None,
        None,
        None,
        None,
        9117,
        Some(Arc::clone(&events)),
    );
    VolumeFixture {
        router,
        events,
        shutdown,
    }
}

/// The `volume.removed` audit records in `events`.
async fn volume_removals(events: &RwLock<crate::bun::events::EventStore>) -> usize {
    events
        .read()
        .await
        .recent(1000, None, None)
        .iter()
        .filter(|event| event.action.as_deref() == Some("volume.removed"))
        .count()
}

/// Two managed volumes, `prod/web/data` and `team-b/web/data`, each holding
/// a file.
fn two_tenant_volumes(volumes_dir: &std::path::Path) -> crate::grill::volume::VolumeManager {
    let volumes = crate::grill::volume::VolumeManager::new(volumes_dir);
    for namespace in ["prod", "team-b"] {
        let volume = volumes
            .create_managed_volume(namespace, "web", std::path::Path::new("/data"), None)
            .unwrap();
        std::fs::write(volume.join("keep"), b"rows").unwrap();
    }
    volumes
}

/// #2121: removing a volume takes a deployer. A read-only token, and a
/// deployer scoped to another namespace, are refused with 403: the volume
/// and its data stay, and no `volume.removed` record is written. The same
/// request from the right deployer then goes through, so the refusals were
/// the gate's and not the fixture's.
#[tokio::test]
async fn a_volume_removal_needs_a_deployer_in_the_volumes_namespace() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let volumes = two_tenant_volumes(volumes_dir.path());
    let token = |name: &str, role, namespace: &str| {
        crate::sesame::token::create_token(
            name,
            role,
            crate::sesame::types::TokenScope {
                apps: None,
                namespaces: Some(vec![namespace.to_string()]),
            },
            None,
        )
        .unwrap()
    };
    let viewer = token("viewer", crate::sesame::types::ApiRole::ReadOnly, "prod");
    let other = token(
        "team-b-deployer",
        crate::sesame::types::ApiRole::Deployer,
        "team-b",
    );
    let owner = token(
        "prod-deployer",
        crate::sesame::types::ApiRole::Deployer,
        "prod",
    );
    let store = crate::sesame::auth::new_token_store();
    for created in [&viewer, &other, &owner] {
        store.write().await.push(created.token.clone());
    }
    let fixture = volume_router_with(volumes_dir.path(), None, Some(store)).await;
    let before = volumes.inventory();

    for (who, plaintext) in [
        ("a read-only token", &viewer.plaintext),
        ("a deployer for team-b", &other.plaintext),
    ] {
        let (status, body) = send_as(
            &fixture.router,
            plaintext,
            "DELETE",
            "/v1/volumes/prod/web?path=/data",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{who}: {body}");
        assert_eq!(volumes.inventory(), before, "{who} removed a volume");
        assert!(volumes_dir.path().join("prod/web/data/keep").exists());
        assert_eq!(volume_removals(&fixture.events).await, 0, "{who}");
    }

    let (status, body) = send_as(
        &fixture.router,
        &owner.plaintext,
        "DELETE",
        "/v1/volumes/prod/web?path=/data",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!volumes_dir.path().join("prod/web/data").exists());
    assert!(volumes_dir.path().join("team-b/web/data/keep").exists());
    assert_eq!(volume_removals(&fixture.events).await, 1);
    fixture.shutdown.cancel();
}

/// #2121: a deployer whose `[permission]` block doesn't grant `deploy`
/// can't remove a volume, though its role and scope allow it. Granting
/// `deploy` then lets the same request through.
#[tokio::test]
async fn a_volume_removal_needs_the_deploy_permission() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let volumes = two_tenant_volumes(volumes_dir.path());
    let council = seeded_council("volume-removal-permission").await;
    let fixture = volume_router_with(volumes_dir.path(), Some(council.clone()), None).await;
    let remove = || {
        let mut request = axum::http::Request::delete("/v1/volumes/prod/web?path=/data")
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(deployer_context());
        fixture.router.clone().oneshot(request)
    };
    let grant = |actions: &[&str]| crate::council::RaftRequest::PermissionSpec {
        name: "ci".into(),
        spec: Box::new(crate::config::PermissionSpec {
            actions: actions.iter().map(|action| action.to_string()).collect(),
            apps: vec!["*".into()],
            namespaces: None,
        }),
    };
    let before = volumes.inventory();

    council.write(grant(&["logs"])).await.unwrap();
    let response = remove().await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        volumes.inventory(),
        before,
        "a refused removal went through"
    );
    assert!(volumes_dir.path().join("prod/web/data/keep").exists());
    assert_eq!(volume_removals(&fixture.events).await, 0);

    council.write(grant(&["deploy"])).await.unwrap();
    let response = remove().await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(!volumes_dir.path().join("prod/web/data").exists());
    assert_eq!(volume_removals(&fixture.events).await, 1);
    fixture.shutdown.cancel();
    council.shutdown().await.unwrap();
}

async fn send_as(app: &Router, token: &str, method: &str, uri: &str) -> (StatusCode, String) {
    let request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// #3353 through the real router and agent: the listing says what set a
/// tombstone aside, from the node's ledger, so `relish volumes` can say a
/// failover's is kept until someone removes it.
#[tokio::test]
async fn the_volume_listing_names_a_failovers_tombstone() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let volumes = crate::grill::volume::VolumeManager::new(volumes_dir.path());
    let live = volumes
        .create_managed_volume("prod", "tombdb", std::path::Path::new("/data"), None)
        .unwrap();
    crate::moves::volume::tombstone(&live, crate::moves::MoveId(7), 1).unwrap();
    let mut ledger = crate::moves::tombstones::TombstoneLedger::default();
    let mut tombstone = crate::moves::tombstones::Tombstone::set_aside(
        crate::moves::Replica {
            app: crate::meat::types::AppId::new("tombdb", "prod"),
            ordinal: 0,
        },
        crate::moves::MoveId(7),
        1,
        "/data".into(),
    );
    tombstone.failover = true;
    ledger.note(tombstone);
    // The test router has no node name, so it answers as `local`.
    crate::moves::tombstones::record_held("local", &ledger);
    let (app, token, shutdown) = volume_router(volumes_dir.path()).await;

    let (status, body) = send_as(&app, &token, "GET", "/v1/volumes").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed: crate::bun::volume_retirement::NodeVolumes = serde_json::from_str(&body).unwrap();
    let origins: Vec<_> = listed
        .volumes
        .iter()
        .map(|volume| (volume.path.as_str(), volume.tombstone))
        .collect();
    assert_eq!(
        origins,
        [(
            "/data.move-tombstone-m7-e1",
            Some(crate::moves::tombstones::TombstoneOrigin::Failover)
        )]
    );
    assert!(body.contains(r#""tombstone":"failover""#), "{body}");
    crate::moves::tombstones::record_held("local", &Default::default());
    shutdown.cancel();
}

/// #2121 through the real router and agent: the listing shows the
/// caller's volumes, an orphaned owned volume goes, and a traversal, an
/// unowned directory, another namespace and a pattern all leave the disk
/// exactly as it was.
#[tokio::test]
async fn an_orphaned_volume_is_removed_and_nothing_else_is_touched() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let volumes = crate::grill::volume::VolumeManager::new(volumes_dir.path());
    for (namespace, app, path) in [
        ("prod", "web", "/data"),
        ("prod", "web", "/cache"),
        ("prod", "db", "/data"),
        ("team-b", "web", "/data"),
    ] {
        let volume = volumes
            .create_managed_volume(namespace, app, std::path::Path::new(path), None)
            .unwrap();
        std::fs::write(volume.join("keep"), b"rows").unwrap();
    }
    std::fs::create_dir_all(volumes_dir.path().join("prod/web/unowned")).unwrap();
    std::fs::write(volumes_dir.path().join("prod/web/unowned/keep"), b"x").unwrap();
    let (app, token, shutdown) = volume_router(volumes_dir.path()).await;

    let (status, body) = send_as(&app, &token, "GET", "/v1/volumes").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed: crate::bun::volume_retirement::NodeVolumes = serde_json::from_str(&body).unwrap();
    let names: Vec<_> = listed
        .volumes
        .iter()
        .map(|volume| format!("{}/{}{}", volume.namespace, volume.app, volume.path))
        .collect();
    assert_eq!(names, ["prod/db/data", "prod/web/cache", "prod/web/data"]);

    let before = volumes.inventory();
    for (uri, expected) in [
        (
            "/v1/volumes/prod/web?path=/../db/data",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/volumes/prod/web?path=../db/data",
            StatusCode::BAD_REQUEST,
        ),
        ("/v1/volumes/prod/web?path=/data/", StatusCode::BAD_REQUEST),
        ("/v1/volumes/prod/web?path=/unowned", StatusCode::NOT_FOUND),
        ("/v1/volumes/prod/web?path=/*", StatusCode::NOT_FOUND),
        (
            "/v1/volumes/prod/web?path=/srv/import",
            StatusCode::NOT_FOUND,
        ),
        ("/v1/volumes/prod/web", StatusCode::BAD_REQUEST),
        ("/v1/volumes/team-b/web?path=/data", StatusCode::FORBIDDEN),
    ] {
        let (status, body) = send_as(&app, &token, "DELETE", uri).await;
        assert_eq!(status, expected, "{uri}: {body}");
    }
    assert_eq!(
        volumes.inventory(),
        before,
        "a refused removal touched a volume"
    );
    assert!(volumes_dir.path().join("prod/web/unowned/keep").exists());

    let (status, body) = send_as(&app, &token, "DELETE", "/v1/volumes/prod/web?path=/data").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let removal: crate::bun::volume_retirement::VolumeRemoval =
        serde_json::from_str(&body).unwrap();
    assert_eq!(
        (removal.app.as_str(), removal.path.as_str()),
        ("web", "/data")
    );
    assert!(removal.freed_bytes > 0, "{removal:?}");
    let left: Vec<_> = volumes
        .inventory()
        .into_iter()
        .map(|volume| format!("{}/{}{}", volume.namespace, volume.app, volume.path))
        .collect();
    assert_eq!(left, ["prod/db/data", "prod/web/cache", "team-b/web/data"]);
    assert!(!volumes_dir.path().join("prod/web/data").exists());
    shutdown.cancel();
}

/// #2121, the maintainer's call: a stopped app's volume may be removed. The
/// node asks its agent (which still refuses a running instance) and the
/// answer says the app starts on an empty volume next time.
#[tokio::test]
async fn a_stopped_apps_volume_is_removed_and_the_answer_says_it_starts_empty() {
    let (commands, mut receiver) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(command) = receiver.recv().await {
            match command {
                AgentCommand::DesiredApps { response } => {
                    let _ = response.send(vec![crate::bun::diagnostics::DesiredAppEvidence {
                        drain_waiting: Vec::new(),
                        force_stopped_on: Vec::new(),
                        moving_copies: Vec::new(),
                        app: "web".into(),
                        namespace: "prod".into(),
                        desired_replicas: 1,
                        scheduled_replicas: 0,
                        placements: Default::default(),
                        service_port: None,
                        volume_held_on: Vec::new(),
                        blocked: None,
                        volume_home_away: None,
                        volume_home_unheard: None,
                        unschedulable: None,
                        volume_homes: vec!["local".into()],
                        managed_volumes: vec!["/data".into()],
                        rollout_failed: None,
                        rollout_waiting_on: Vec::new(),
                        owner: None,
                        stopped: true,
                        cpu_autoscale: None,
                        standby: None,
                        last_rehearsal: None,
                    }]);
                }
                AgentCommand::VolumeRemove { response, .. } => {
                    let _ = response.send(Ok(crate::grill::volume::RetiredVolume {
                        backend: crate::grill::btrfs::VolumeBackend::Plain,
                        freed_bytes: 4096,
                    }));
                }
                _ => {}
            }
        }
    });
    let app = router(
        commands, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    );

    let request = axum::http::Request::builder()
        .method("DELETE")
        .uri("/v1/volumes/prod/web?path=/data")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes);

    assert_eq!(status, StatusCode::OK, "{body}");
    let removal: crate::bun::volume_retirement::VolumeRemoval =
        serde_json::from_str(&body).unwrap();
    assert!(removal.app_stopped, "{body}");
    assert_eq!(removal.freed_bytes, 4096);
}

/// #2121: the node refuses a volume the desired state says an app still
/// claims, naming the app and the node, and never asks its agent to
/// remove it.
#[tokio::test]
async fn a_volume_an_app_still_claims_is_refused_naming_the_app_and_node() {
    let (commands, mut receiver) = mpsc::channel(8);
    let (asked_tx, mut asked_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(command) = receiver.recv().await {
            match command {
                AgentCommand::DesiredApps { response } => {
                    let _ = response.send(vec![crate::bun::diagnostics::DesiredAppEvidence {
                        drain_waiting: Vec::new(),
                        force_stopped_on: Vec::new(),
                        moving_copies: Vec::new(),
                        app: "web".into(),
                        namespace: "prod".into(),
                        desired_replicas: 1,
                        scheduled_replicas: 1,
                        placements: [("local".to_string(), 1)].into_iter().collect(),
                        service_port: None,
                        volume_held_on: Vec::new(),
                        blocked: None,
                        volume_home_away: None,
                        volume_home_unheard: None,
                        unschedulable: None,
                        volume_homes: vec!["local".into()],
                        managed_volumes: vec!["/data".into()],
                        rollout_failed: None,
                        rollout_waiting_on: Vec::new(),
                        owner: None,
                        stopped: false,
                        cpu_autoscale: None,
                        standby: None,
                        last_rehearsal: None,
                    }]);
                }
                AgentCommand::VolumeRemove { response, .. } => {
                    let _ = asked_tx.send(());
                    let _ = response.send(Err(
                        crate::bun::volume_retirement::VolumeRemovalError::Task("unused".into()),
                    ));
                }
                _ => {}
            }
        }
    });
    let app = router(
        commands, None, None, None, None, None, None, None, None, None, None, None, 9117, None,
    );

    let request = axum::http::Request::builder()
        .method("DELETE")
        .uri("/v1/volumes/prod/web?path=/data")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes);

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("prod/web is placed on local"), "{body}");
    assert!(
        asked_rx.try_recv().is_err(),
        "the agent was asked to remove it"
    );
}

/// #656: an Admin cordons a node, drains it and puts it back, and each
/// step lands in the council's cordon record and drain records.
#[tokio::test]
async fn admin_cordons_drains_and_uncordons_a_node() {
    let (admin, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Admin);
    let council = seeded_council("drain-api").await;
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(council.clone()),
    )
    .await;

    let (status, body) =
        post_authenticated(app.clone(), "/v1/nodes/node-2/cordon", &plaintext, "", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let cordon: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(cordon["cordoned"], true);
    assert_eq!(cordon["cordoned_by"][0]["reason"], "operator");

    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/nodes/node-2/drain",
        &plaintext,
        r#"{"timeout_secs": 60}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let drain: crate::cluster::drain::DrainStatus = serde_json::from_slice(&body).unwrap();
    assert_eq!(drain.node, "node-2");
    assert_eq!(drain.phase, crate::cluster::drain::DrainPhase::Drained);
    assert_eq!(drain.deadline_unix_secs - drain.started_at_unix_secs, 60);
    let desired = council.desired_state().await;
    assert!(
        desired
            .cordons
            .holds("node-2", crate::cluster::cordon::CordonReason::Drain)
    );
    assert!(
        !desired.drains["node-2"].set_by.is_empty(),
        "it names who drained"
    );

    let (status, _) = get_authenticated(app.clone(), "/v1/nodes/node-2/drain", &plaintext).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/nodes/node-2/uncordon",
        &plaintext,
        "",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let cordon: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(cordon["cordoned"], false);
    let desired = council.desired_state().await;
    assert!(desired.drains.is_empty());
    assert!(desired.cordons.is_empty());

    let (status, _) = get_authenticated(app, "/v1/nodes/node-2/drain", &plaintext).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// #631: `GET /v1/resilience` needs a cluster: a standalone node says so,
/// with 503, never an empty "nothing at risk". The leader with no scheduler
/// wired (this harness) says that.
#[tokio::test]
async fn a_resilience_assessment_needs_a_cluster_and_its_scheduler() {
    let (reader, plaintext) = named_user_token("rita", crate::sesame::types::ApiRole::ReadOnly);
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![reader.clone()],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        None,
    )
    .await;
    let (status, body) = get_authenticated(app, "/v1/resilience", &plaintext).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8_lossy(&body).contains("standalone"));
    shutdown.cancel();

    let council = seeded_council("resilience-api").await;
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![reader],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    let (status, body) = get_authenticated(app, "/v1/resilience", &plaintext).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8_lossy(&body).contains("no scheduler"));
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// #631: the assessment names every app and node, so a namespace-scoped
/// token is refused.
#[tokio::test]
async fn a_scoped_token_is_refused_the_resilience_assessment() {
    let (app, shutdown, tok) = setup_scoped_to_namespace("team-a").await;
    assert_eq!(
        get_status(app, "/v1/resilience", Some(&tok)).await,
        StatusCode::FORBIDDEN
    );
    shutdown.cancel();
}

/// #631: a follower forwards the read to the leader as the caller, and a
/// node that a forward reached but doesn't lead refuses rather than loop.
#[tokio::test]
async fn a_follower_forwards_the_resilience_assessment_to_the_leader() {
    let (reader, key) = a_user_token(crate::sesame::types::ApiRole::ReadOnly);
    let (follower, seen, nodes) = follower_of_a_recording_leader(reader).await;
    let (status, reply) =
        send_bounded(follower.clone(), "GET", "/v1/resilience", &key, "", &[]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert!(reply.contains("recorded by the leader"), "{reply}");
    let seen = seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/v1/resilience");
    assert_eq!(seen[0].1.as_deref(), Some(format!("Bearer {key}").as_str()));

    let (status, reply) = send_bounded(
        follower,
        "GET",
        "/v1/resilience",
        &key,
        "",
        &[(super::upgrade::UPGRADE_FORWARDED_HEADER, "1")],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert!(reply.contains("named the leader but isn't"), "{reply}");
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}

/// #3098, found by #656's exit test: a forced drain's first answer, the one
/// `relish drain --force --no-wait -o json` prints, comes before the
/// leader's pass drops the stopped replica's placement. It lists the
/// replica as stopping and as a forced stop, not as blocked, and the node
/// isn't drained.
#[tokio::test]
async fn a_forced_drains_first_answer_lists_the_replica_as_stopping_not_blocked() {
    use crate::council::CouncilResponse;
    use crate::meat::Resources;
    use crate::meat::types::{AppId, NodeId, Placement, SchedulingDecision};

    let (admin, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Admin);
    let council = seeded_council("drain-api-forced").await;
    let db = AppId::new("db", "default");
    let mut spec: crate::config::AppSpec = toml::from_str(r#"image = "db:1""#).unwrap();
    spec.volumes.push(crate::config::types::VolumeSpec {
        path: "/data".into(),
        source: None,
        size: None,
        holds_devices: false,
    });
    for request in [
        crate::council::RaftRequest::AppSpec {
            app_id: db.clone(),
            spec: Box::new(spec),
        },
        crate::council::RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: db.clone(),
            placements: vec![Placement {
                node_id: NodeId::new("node-2"),
                resources: Resources::new(500, 1024, 0),
                ordinal: 0,
            }],
        }),
    ] {
        assert!(!matches!(
            write_admission_fixture(&council, request).await.unwrap(),
            CouncilResponse::Refused { .. }
        ));
    }
    // No scheduler runs here, so the placement stays, as it does until the
    // leader's next pass.
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(council.clone()),
    )
    .await;

    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/nodes/node-2/drain",
        &plaintext,
        r#"{"force": true}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let drain: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(drain["phase"], "draining", "{drain}");
    assert_eq!(drain["blocked"], serde_json::json!([]), "{drain}");
    assert_eq!(drain["stopping"][0]["ordinal"], 0, "{drain}");
    assert_eq!(drain["stopping"].as_array().unwrap().len(), 1, "{drain}");
    assert_eq!(drain["stopped"][0]["blocker"], "managed_volume", "{drain}");
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// The review of #3090: a cordon and a drain record who set them. A node
/// whose API has no tokens yet lets every request through with no one to
/// name, so it refuses both with a reason that says so, not the council's
/// "a cordon names who set it", which reads like the operator's mistake.
#[tokio::test]
async fn a_cordon_or_drain_with_no_one_to_name_is_refused_clearly() {
    let council = seeded_council("drain-api-anonymous").await;
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        Vec::new(),
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    for verb in ["cordon", "drain"] {
        let (status, body) = post_authenticated(
            app.clone(),
            &format!("/v1/nodes/node-2/{verb}"),
            "anything",
            "{}",
            None,
        )
        .await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{verb}: {body}");
        assert!(body.contains("no API tokens yet"), "{verb}: {body}");
    }
    let desired = council.desired_state().await;
    assert!(desired.cordons.is_empty() && desired.drains.is_empty());
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// An API with tokens, a council and a gossip membership of `names`.
async fn setup_with_council_and_members(
    tokens: Vec<crate::sesame::types::ApiToken>,
    council: Arc<crate::council::CouncilNode>,
    names: &[&str],
) -> (
    Router,
    CancellationToken,
    Arc<RwLock<Vec<NodeMembershipInfo>>>,
) {
    setup_with_council_members_and_reports(tokens, council, names, None).await
}

/// [`setup_with_council_and_members`], with a reporting tree when
/// `aggregated` is given, as a leader has.
async fn setup_with_council_members_and_reports(
    tokens: Vec<crate::sesame::types::ApiToken>,
    council: Arc<crate::council::CouncilNode>,
    names: &[&str],
    aggregated: Option<tokio::sync::watch::Receiver<crate::reporting::aggregator::AggregatedState>>,
) -> (
    Router,
    CancellationToken,
    Arc<RwLock<Vec<NodeMembershipInfo>>>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let mut agent = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    tokio::spawn(async move {
        agent.run().await;
    });
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    let membership = Arc::new(RwLock::new(
        names
            .iter()
            .map(|name| NodeMembershipInfo {
                node_id: crate::meat::NodeId::new(*name),
                address: "127.0.0.1:1".parse().unwrap(),
                api_advertised: true,
                jobs: None,
            })
            .collect::<Vec<_>>(),
    ));
    let app = router_with_upgrade(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        Some(store),
        None,
        None,
        Some(membership.clone()),
        None,
        None,
        9117,
        None,
        None,
        aggregated,
        "default".to_string(),
        None,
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
    (app, shutdown, membership)
}

/// #3098, found by #656's exit test: `relish cordon node-1` on a quickstart
/// cluster, whose nodes are named `rb-…-1`, got a 404 that didn't say what
/// the names are. `node-N` is `relish local`'s shorthand and no cluster
/// name, so the verbs still refuse it, and now name the live nodes.
/// Uncordon used to answer such a name with success.
#[tokio::test]
async fn a_maintenance_verb_given_a_name_no_node_has_names_the_live_nodes() {
    let (admin, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Admin);
    let council = seeded_council("drain-api-names").await;
    let (app, shutdown, membership) = setup_with_council_and_members(
        vec![admin],
        council.clone(),
        &["rb-b61a-2", "rb-b61a-1", "rb-b61a-3"],
    )
    .await;

    for verb in ["cordon", "drain", "uncordon"] {
        let (status, body) = post_authenticated(
            app.clone(),
            &format!("/v1/nodes/node-1/{verb}"),
            &plaintext,
            "",
            None,
        )
        .await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::NOT_FOUND, "{verb}: {body}");
        assert!(
            body.contains(
                "no live node named node-1: the live nodes are rb-b61a-1, rb-b61a-2, rb-b61a-3"
            ),
            "{verb}: {body}"
        );
    }
    let (status, body) = get_authenticated(app.clone(), "/v1/nodes/node-1/drain", &plaintext).await;
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.contains("the live nodes are rb-b61a-1"), "{body}");
    let desired = council.desired_state().await;
    assert!(desired.cordons.is_empty() && desired.drains.is_empty());

    // A real node that isn't being drained still gets the drain's own answer.
    let (status, body) =
        get_authenticated(app.clone(), "/v1/nodes/rb-b61a-1/drain", &plaintext).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(String::from_utf8_lossy(&body).contains("isn't being drained"));

    // A cordoned node that has since gone can still be uncordoned, in one
    // council entry (#3098).
    let (status, _) = post_authenticated(
        app.clone(),
        "/v1/nodes/rb-b61a-3/drain",
        &plaintext,
        "",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    membership
        .write()
        .await
        .retain(|member| member.node_id.0 != "rb-b61a-3");
    let before = council.desired_state().await.last_applied_log;
    let (status, body) = post_authenticated(
        app.clone(),
        "/v1/nodes/rb-b61a-3/uncordon",
        &plaintext,
        "",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let desired = council.desired_state().await;
    assert!(desired.cordons.is_empty() && desired.drains.is_empty());
    assert_eq!(
        desired.last_applied_log.map(|log| log.index),
        before.map(|log| log.index + 1),
        "uncordon is one council entry"
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// The review of #3134, through the real route. The API's live members
/// are gossip's `Alive` ones only, and the drain took "not among them" for
/// "gone". A draining node that misses one probe turns `Suspect`, and its
/// drain then read `drained` while it still ran everything: `relish drain`
/// would exit 0 and an operator might power it off. A suspect node's drain
/// waits for its report; only a node gossip confirms dead has gone.
#[tokio::test]
async fn a_suspect_nodes_drain_waits_for_its_report_and_a_dead_nodes_is_drained() {
    use crate::mustard::state::NodeState;
    let (admin, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Admin);
    let council = seeded_council("drain-api-suspect").await;
    // A leader with a reporting tree that has heard from nobody.
    let (_reports_tx, reports_rx) =
        tokio::sync::watch::channel(crate::reporting::aggregator::AggregatedState::default());
    let (app, shutdown, membership) = setup_with_council_members_and_reports(
        vec![admin],
        council.clone(),
        &["n-a", "n-b"],
        Some(reports_rx),
    )
    .await;
    let known = KnownMembers::default();
    let app = app.layer(axum::Extension(known.clone()));
    let roster = |state_of_b: NodeState| {
        [("n-a", NodeState::Alive), ("n-b", state_of_b)]
            .into_iter()
            .map(|(name, state)| RosterMember {
                info: NodeMembershipInfo {
                    node_id: crate::meat::NodeId::new(name),
                    address: "127.0.0.1:1".parse().unwrap(),
                    api_advertised: true,
                    jobs: None,
                },
                gossip_address: "127.0.0.1:2".parse().unwrap(),
                state,
                incarnation: 1,
                labels: crate::meat::NodeLabels::Heard(Default::default()),
            })
            .collect::<Vec<_>>()
    };
    let nobody_retired = std::collections::BTreeSet::new();
    known
        .refresh(
            roster(NodeState::Alive),
            &nobody_retired,
            std::time::Instant::now(),
        )
        .await;

    let (status, body) =
        post_authenticated(app.clone(), "/v1/nodes/n-b/drain", &plaintext, "", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let read = async || {
        let (status, body) =
            get_authenticated(app.clone(), "/v1/nodes/n-b/drain", &plaintext).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()
    };

    // One missed probe: gossip suspects n-b, and the API's live list drops it.
    membership
        .write()
        .await
        .retain(|member| member.node_id.0 != "n-b");
    known
        .refresh(
            roster(NodeState::Suspect),
            &nobody_retired,
            std::time::Instant::now(),
        )
        .await;
    let suspect = read().await;
    assert_eq!(suspect["phase"], "draining", "{suspect}");
    assert_eq!(suspect["awaiting_report"], true, "{suspect}");

    // Gossip confirms it dead: it runs nothing, and the drain is done.
    known
        .refresh(
            roster(NodeState::Dead),
            &nobody_retired,
            std::time::Instant::now(),
        )
        .await;
    let dead = read().await;
    assert_eq!(dead["phase"], "drained", "{dead}");
    assert_eq!(dead["awaiting_report"], false, "{dead}");
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// A refusal names at most eight live nodes, then counts the rest.
#[tokio::test]
async fn a_refusal_on_a_large_cluster_names_eight_nodes_and_counts_the_rest() {
    let (admin, plaintext) = named_user_token("alice", crate::sesame::types::ApiRole::Admin);
    let council = seeded_council("drain-api-many-names").await;
    let names: Vec<String> = (0..11).map(|n| format!("n{n:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (app, shutdown, _membership) =
        setup_with_council_and_members(vec![admin], council.clone(), &names).await;
    let (status, body) =
        post_authenticated(app, "/v1/nodes/typo/cordon", &plaintext, "", None).await;
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(
        body.contains("the live nodes are n00, n01, n02, n03, n04, n05, n06, n07 and 3 more"),
        "{body}"
    );
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// #656: cordon, drain and uncordon change where every tenant's work runs,
/// so a Deployer is refused all three, and nothing reaches the council.
#[tokio::test]
async fn deployer_cannot_cordon_drain_or_uncordon() {
    let (deployer, plaintext) = a_user_token(crate::sesame::types::ApiRole::Deployer);
    let council = seeded_council("drain-api-deployer").await;
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![deployer],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(council.clone()),
    )
    .await;
    for verb in ["cordon", "drain", "uncordon"] {
        let status = post_status(
            app.clone(),
            &format!("/v1/nodes/node-2/{verb}"),
            &plaintext,
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{verb}");
    }
    let desired = council.desired_state().await;
    assert!(desired.cordons.is_empty() && desired.drains.is_empty());
    shutdown.cancel();
    council.shutdown().await.unwrap();
}
