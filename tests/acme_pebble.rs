//! ACME against Pebble, Let's Encrypt's test CA (#1667).
//!
//! Pebble runs as a child process with its own directory root and a DNS
//! server that answers every name with 127.0.0.1, so its HTTP-01 validation
//! reaches the ingress under test. `make test-acme` fetches the pinned
//! binaries (`scripts/pebble/fetch.sh`) and runs this binary with
//! `RELIABURGER_PEBBLE_DIR` set.

use std::sync::Arc;
use std::time::Duration;

use reliaburger::bun::acme::{AcmeLeader, CouncilChallengePublisher};
use reliaburger::council::CouncilNode;
use reliaburger::council::types::RaftRequest;
use reliaburger::wrapper::acme::AcmeSettings;
use reliaburger::wrapper::acme::order::order_certificate;
use reliaburger::wrapper::proxy::bind_proxy_with_acme;
use reliaburger::wrapper::routing::RoutingTable;
use reliaburger::wrapper::types::WrapperConfig;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

#[path = "support/pebble.rs"]
mod pebble;
use pebble::{Pebble, PebbleOptions, pebble_dir};

const HOST: &str = "shop.example.com";

/// The binaries, or a panic saying how to get them.
fn binaries() -> std::path::PathBuf {
    pebble_dir().unwrap_or_else(|| {
        panic!(
            "{} is unset: run `make test-acme`, or set it to the output of \
             scripts/pebble/fetch.sh",
            pebble::PEBBLE_DIR_ENV
        )
    })
}

/// A one-node council that leads, with a wrapping key to seal with.
async fn leader_council() -> Arc<CouncilNode> {
    use reliaburger::council::log_store::MemLogStore;
    use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use reliaburger::council::state_machine::CouncilStateMachine;
    use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo};

    let router = InMemoryRaftRouter::new();
    let node = CouncilNode::new(
        1,
        CouncilConfig::default(),
        InMemoryRaftNetworkFactory::new(1, router.clone()),
        MemLogStore::new(),
        CouncilStateMachine::new(),
        Some([42; 32]),
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    node.initialize(std::collections::BTreeMap::from([(
        1,
        CouncilNodeInfo {
            addr: "127.0.0.1:1".parse().unwrap(),
            name: "node-1".into(),
        },
    )]))
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !node.is_leader().await {
        assert!(tokio::time::Instant::now() < deadline, "no leader");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Arc::new(node)
}

/// Apply one app whose ingress has `tls = "acme"` for [`HOST`].
async fn apply_acme_app(council: &CouncilNode) {
    let config = reliaburger::config::Config::parse(&format!(
        "[app.shop]\nimage = \"shop:v1\"\nport = 8080\n[app.shop.ingress]\nhost = \"{HOST}\"\ntls = \"acme\"\n"
    ))
    .unwrap();
    let spec = config.app["shop"].clone();
    council
        .write(RaftRequest::AppSpec {
            app_id: reliaburger::meat::AppId::new("shop", "default"),
            spec: Box::new(spec),
        })
        .await
        .unwrap();
}

/// Step 1 of the plan: the leader creates the cluster's account with the
/// CA, sealed in council state, and the ingress answers the CA's HTTP-01
/// challenge from council state, so the CA validates the host and issues.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run with make test-acme"]
async fn the_leader_registers_and_the_ingress_answers_pebbles_challenge() {
    let bin = binaries();
    let council = leader_council().await;
    let shutdown = CancellationToken::new();

    // The ingress first, so Pebble can be told which port to validate on.
    let proxy = bind_proxy_with_acme(
        WrapperConfig {
            http_port: 0,
            https_port: 0,
            ..WrapperConfig::default()
        },
        Arc::new(RwLock::new(RoutingTable::new())),
        None,
        None,
        Some(reliaburger::wrapper::acme::IngressAcme {
            updates: council.acme_updates(),
            wrapping_key: council.wrapping_ikm().copied(),
        }),
        None,
        shutdown.clone(),
    )
    .await
    .unwrap();
    let http_port = proxy.http_addr.port();
    tokio::spawn(proxy.serve());

    let pebble = Pebble::start(
        &bin,
        PebbleOptions {
            http_port,
            validity: Duration::from_secs(3600),
        },
    )
    .await;
    let settings = AcmeSettings {
        directory: pebble.directory.clone(),
        contact: "ops@example.com".to_string(),
        directory_roots_pem: Some(pebble.directory_root_pem.clone()),
    };

    let mut leader = AcmeLeader::new(Arc::clone(&council), Some(settings.clone()));
    leader.tick(0).await;
    assert_eq!(
        council
            .read_desired(|desired| desired.acme.settings.clone())
            .await,
        Some(settings.clone()),
        "the leader seeds the cluster's settings"
    );
    // No `acme` route yet, so no account.
    leader.tick(0).await;
    assert!(
        council
            .read_desired(|desired| desired.acme.account.is_none())
            .await
    );

    apply_acme_app(&council).await;
    leader.tick(0).await;
    let stored = council
        .read_desired(|desired| desired.acme.account.clone())
        .await
        .unwrap_or_else(|| panic!("no account was created; Pebble:\n{}", pebble.logs()));
    assert_eq!(stored.directory, pebble.directory);
    assert!(stored.account_url.starts_with("https://127.0.0.1:"));
    let snapshot = serde_json::to_string(&stored).unwrap();
    assert!(
        !snapshot.contains("key_pkcs8"),
        "the account key is sealed: {snapshot}"
    );

    // The leader that reopens the account from council state can order
    // with it; the CA validates by fetching the challenge from the ingress.
    let mut reopened = AcmeLeader::new(Arc::clone(&council), Some(settings));
    reopened.tick(0).await;
    let account = reopened.account().expect("the account reopens").clone();
    let mut publisher = CouncilChallengePublisher::new(Arc::clone(&council));
    let issued = order_certificate(&account, HOST, &mut publisher)
        .await
        .unwrap_or_else(|error| panic!("order failed: {error}; Pebble:\n{}", pebble.logs()));
    assert!(issued.chain_pem.contains("BEGIN CERTIFICATE"));
    assert!(issued.not_after_unix > issued.not_before_unix);
    assert!(
        council
            .read_desired(|desired| desired.acme.challenges.is_empty())
            .await,
        "every challenge is withdrawn after the order"
    );

    shutdown.cancel();
    council.shutdown().await.ok();
}

/// A council node on the real TCP Raft transport, and the address it bound.
async fn tcp_node(
    id: u64,
    shutdown: &CancellationToken,
) -> (Arc<CouncilNode>, std::net::SocketAddr) {
    use reliaburger::council::log_store::MemLogStore;
    use reliaburger::council::network::TcpRaftNetworkFactory;
    use reliaburger::council::state_machine::CouncilStateMachine;
    use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo};

    // Every node holds the same cluster wrapping key, as nodes built from
    // one master key do: the leader seals with it, every node unseals.
    let council = Arc::new(
        CouncilNode::new(
            id,
            CouncilConfig::default(),
            TcpRaftNetworkFactory::new(id),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some([42; 32]),
        )
        .await
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bound = listener.local_addr().unwrap();
    let raft = council.raft().clone();
    let contact = council.leader_contact();
    let shutdown = shutdown.clone();
    let admission = reliaburger::council::admission::RaftAdmission::without_vouching().expecting(
        reliaburger::council::admission::ExpectedCouncil::new(
            [(
                1,
                CouncilNodeInfo {
                    addr: "127.0.0.1:1".parse().unwrap(),
                    name: "n1".to_string(),
                },
            )]
            .into_iter()
            .collect(),
        ),
    );
    tokio::spawn(async move {
        reliaburger::council::network::serve_raft_rpc_with_admission(
            listener,
            raft,
            contact,
            shutdown,
            None,
            reliaburger::council::fence::RecoveryFence::serving(0),
            reliaburger::smoker::node_fault::NodeTransportGate::new(),
            None,
            reliaburger::council::network::RaftBlocklist::default(),
            admission,
        )
        .await;
    });
    (council, bound)
}

/// Grow node 1 to a council of three and wait for both followers to apply
/// it.
async fn grow_to_three(nodes: &[(Arc<CouncilNode>, std::net::SocketAddr)]) {
    use reliaburger::council::types::CouncilNodeInfo;
    let info = |index: usize| CouncilNodeInfo {
        addr: nodes[index].1,
        name: format!("n{}", index + 1),
    };
    let first = &nodes[0].0;
    first
        .initialize(std::collections::BTreeMap::from([(1, info(0))]))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !first.is_leader().await {
        assert!(tokio::time::Instant::now() < deadline, "node 1 never led");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    first.add_learner(2, info(1)).await.unwrap();
    first.add_learner(3, info(2)).await.unwrap();
    first
        .change_membership(std::collections::BTreeSet::from([1, 2, 3]))
        .await
        .unwrap();
    let voters = |node: &CouncilNode| -> std::collections::BTreeSet<u64> {
        node.metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect()
    };
    let three = std::collections::BTreeSet::from([1, 2, 3]);
    while voters(&nodes[1].0) != three || voters(&nodes[2].0) != three {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the council never grew"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A backend that answers every request with `ok`.
async fn backend(shutdown: CancellationToken) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(|| async { "ok" });
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown.cancelled().await })
            .await
            .ok();
    });
    port
}

/// A routing table with one `tls = "acme"` route for [`HOST`] to the
/// backend on `backend_port`.
fn acme_routes(backend_port: u16) -> Arc<RwLock<RoutingTable>> {
    use reliaburger::onion::service_id::ServiceId;
    use reliaburger::onion::service_map::ServiceMap;
    use reliaburger::onion::types::BackendInstance;

    let mut map = ServiceMap::new();
    map.register_app("shop", "default", 8080, None).unwrap();
    map.add_backend(
        &ServiceId::new("default", "shop"),
        BackendInstance {
            instance_id: "shop-0".to_string(),
            node_ip: std::net::Ipv4Addr::LOCALHOST,
            host_port: backend_port,
            healthy: true,
            local: true,
        },
    )
    .unwrap();
    let configs = std::collections::HashMap::from([(
        ("default".to_string(), "shop".to_string()),
        reliaburger::config::app::IngressSpec {
            host: HOST.to_string(),
            path: None,
            tls: Some("acme".to_string()),
            websocket: None,
            rate_limit_rps: None,
            rate_limit_burst: None,
        },
    )]);
    let mut table = RoutingTable::new();
    table.rebuild(&map, &configs).unwrap();
    Arc::new(RwLock::new(table))
}

/// GET `https://HOST/` from the ingress on `https_port`, trusting only
/// `root_pem`.
async fn fetch_over_tls(root_pem: &str, https_port: u16) -> Result<String, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(root_pem.as_bytes()).unwrap()])
        .resolve(
            HOST,
            std::net::SocketAddr::from(([127, 0, 0, 1], https_port)),
        )
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let response = client
        .get(format!("https://{HOST}:{https_port}/"))
        .send()
        .await
        .map_err(|error| format!("{error:?}"))?;
    response.text().await.map_err(|error| error.to_string())
}

/// Step 2 of the plan: on a three-node council, the leader orders on its
/// own, Pebble validates against a follower's ingress, and every node
/// serves the issued certificate. Before it's issued, the host gets the
/// cluster's leaf, which a client trusting only Pebble refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "run with make test-acme"]
async fn three_nodes_serve_the_certificate_the_leader_ordered() {
    let bin = binaries();
    let shutdown = CancellationToken::new();
    let mut nodes = Vec::new();
    for id in 1..=3 {
        nodes.push(tcp_node(id, &shutdown).await);
    }
    grow_to_three(&nodes).await;

    let backend_port = backend(shutdown.clone()).await;
    let mut https_ports = Vec::new();
    let mut http_ports = Vec::new();
    for (council, _) in &nodes {
        let proxy = bind_proxy_with_acme(
            WrapperConfig {
                http_port: 0,
                https_port: 0,
                ..WrapperConfig::default()
            },
            acme_routes(backend_port),
            None,
            None,
            Some(reliaburger::wrapper::acme::IngressAcme {
                updates: council.acme_updates(),
                wrapping_key: council.wrapping_ikm().copied(),
            }),
            None,
            shutdown.clone(),
        )
        .await
        .unwrap();
        http_ports.push(proxy.http_addr.port());
        https_ports.push(proxy.https_addr.port());
        tokio::spawn(proxy.serve());
    }

    // The CA validates against node 2, a follower: the challenge must reach
    // it through Raft.
    let pebble = Pebble::start(
        &bin,
        PebbleOptions {
            http_port: http_ports[1],
            validity: Duration::from_secs(3600),
        },
    )
    .await;
    let settings = AcmeSettings {
        directory: pebble.directory.clone(),
        contact: "ops@example.com".to_string(),
        directory_roots_pem: Some(pebble.directory_root_pem.clone()),
    };
    for (council, _) in &nodes {
        let mut leader = AcmeLeader::new(Arc::clone(council), Some(settings.clone()));
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            while !shutdown.is_cancelled() {
                leader
                    .tick(time::OffsetDateTime::now_utc().unix_timestamp())
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }

    let issuing_root = pebble.issuing_root_pem().await;
    assert!(
        fetch_over_tls(&issuing_root, https_ports[0]).await.is_err(),
        "nothing Pebble issued is served before the order"
    );

    apply_acme_app(&nodes[0].0).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let stored = nodes[0]
            .0
            .read_desired(|desired| desired.acme.certificates.contains_key(HOST))
            .await;
        if stored {
            break;
        }
        let failing = nodes[0]
            .0
            .read_desired(|desired| desired.acme.failing.get(HOST).cloned())
            .await;
        assert!(
            tokio::time::Instant::now() < deadline,
            "no certificate was stored (failing: {failing:?}); Pebble:\n{}",
            pebble.logs()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    for (index, port) in https_ports.iter().enumerate() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match fetch_over_tls(&issuing_root, *port).await {
                Ok(body) => {
                    assert_eq!(body, "ok");
                    break;
                }
                Err(error) => assert!(
                    tokio::time::Instant::now() < deadline,
                    "node {} never served the certificate: {error}",
                    index + 1
                ),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    for (council, _) in &nodes {
        assert!(
            council
                .read_desired(|desired| desired.acme.challenges.is_empty())
                .await,
            "every challenge is withdrawn"
        );
    }

    shutdown.cancel();
    for (council, _) in &nodes {
        council.shutdown().await.ok();
    }
}
