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

#[path = "support/bun_process.rs"]
mod bun_process;
#[path = "support/pebble.rs"]
mod pebble;
use pebble::{Pebble, PebbleOptions, PebblePorts, pebble_dir};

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
    let issued = order_certificate(&account, HOST, None, &mut publisher)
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
            idle_timeout: None,
            max_request_body: None,
        },
    )]);
    let mut table = RoutingTable::new();
    table.rebuild(&map, &configs).unwrap();
    Arc::new(RwLock::new(table))
}

/// GET `https://HOST/` from the ingress on `https_port`, trusting only
/// `root_pem`.
async fn fetch_over_tls(root_pem: &str, https_port: u16) -> Result<String, String> {
    let _ = reliaburger::tls_provider::ring().install_default();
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

/// The leaf certificate the ingress on `https_port` serves for [`HOST`], as
/// DER, from a handshake that trusts only `root_pem`.
async fn served_leaf(root_pem: &str, https_port: u16) -> Result<Vec<u8>, String> {
    let _ = reliaburger::tls_provider::ring().install_default();
    let mut roots = rustls::RootCertStore::empty();
    for block in pem::parse_many(root_pem).map_err(|error| error.to_string())? {
        roots
            .add(rustls::pki_types::CertificateDer::from(
                block.into_contents(),
            ))
            .map_err(|error| error.to_string())?;
    }
    let config = reliaburger::tls_provider::client_config_builder()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", https_port))
        .await
        .map_err(|error| error.to_string())?;
    let name = rustls::pki_types::ServerName::try_from(HOST.to_string()).unwrap();
    let tls = tokio::time::timeout(Duration::from_secs(5), connector.connect(name, stream))
        .await
        .map_err(|_| "handshake timed out".to_string())?
        .map_err(|error| error.to_string())?;
    tls.get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .map(|leaf| leaf.to_vec())
        .ok_or_else(|| "no certificate".to_string())
}

/// F08's completion test, "renewal under live traffic": with certificates
/// that last 30 seconds, the leader renews on its own (the CA's ARI window,
/// or two-thirds of the life), every node switches to the new certificate,
/// and requests to all three nodes, each on a fresh TLS connection, never
/// fail while it happens.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "run with make test-acme"]
async fn renewal_under_live_traffic_fails_no_request() {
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
    let pebble = Pebble::start(
        &bin,
        PebbleOptions {
            http_port: http_ports[2],
            validity: Duration::from_secs(30),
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
    apply_acme_app(&nodes[0].0).await;

    // Wait for the first certificate on every node.
    let first = wait_for_certificate(&nodes[0].0, None, &pebble).await;
    for port in &https_ports {
        wait_until_served(&issuing_root, *port, &first).await;
    }

    // Pebble speaks ARI: the leader asks for the renewal window at once.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let window = nodes[0]
            .0
            .read_desired(|desired| {
                desired
                    .acme
                    .certificates
                    .get(HOST)
                    .and_then(|certificate| certificate.renewal_window)
            })
            .await;
        if let Some(window) = window {
            assert!(window.start_unix <= window.end_unix);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the leader never recorded Pebble's renewal window; Pebble:\n{}",
            pebble.logs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Live traffic: every node, a fresh TLS connection per request.
    let failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let successes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let traffic = CancellationToken::new();
    let mut drivers = Vec::new();
    for port in https_ports.clone() {
        let (failures, successes, traffic) = (
            Arc::clone(&failures),
            Arc::clone(&successes),
            traffic.clone(),
        );
        let root = issuing_root.clone();
        drivers.push(tokio::spawn(async move {
            let _ = reliaburger::tls_provider::ring().install_default();
            let client = reqwest::Client::builder()
                .tls_certs_only([reqwest::Certificate::from_pem(root.as_bytes()).unwrap()])
                .resolve(HOST, std::net::SocketAddr::from(([127, 0, 0, 1], port)))
                .pool_max_idle_per_host(0)
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let mut last_error = None;
            while !traffic.is_cancelled() {
                match client.get(format!("https://{HOST}:{port}/")).send().await {
                    Ok(response) if response.status().is_success() => {
                        successes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(response) => {
                        failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        last_error = Some(format!("status {}", response.status()));
                    }
                    Err(error) => {
                        failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        last_error = Some(format!("{error:?}"));
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            last_error
        }));
    }

    // The renewal: a different certificate, stored and served everywhere.
    let renewed = wait_for_certificate(&nodes[0].0, Some(&first), &pebble).await;
    for port in &https_ports {
        wait_until_served(&issuing_root, *port, &renewed).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    traffic.cancel();
    let mut errors = Vec::new();
    for driver in drivers {
        errors.extend(driver.await.unwrap());
    }
    let failed = failures.load(std::sync::atomic::Ordering::Relaxed);
    let served = successes.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        failed, 0,
        "{failed} request(s) failed across the renewal: {errors:?}"
    );
    assert!(served > 30, "only {served} requests ran");

    shutdown.cancel();
    for (council, _) in &nodes {
        council.shutdown().await.ok();
    }
}

/// Wait until council state holds a certificate for [`HOST`] other than
/// `previous`, and return its chain.
async fn wait_for_certificate(
    council: &CouncilNode,
    previous: Option<&str>,
    pebble: &Pebble,
) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        let chain = council
            .read_desired(|desired| {
                desired
                    .acme
                    .certificates
                    .get(HOST)
                    .map(|certificate| certificate.chain_pem.clone())
            })
            .await;
        if let Some(chain) = chain
            && Some(chain.as_str()) != previous
        {
            return chain;
        }
        let failing = council
            .read_desired(|desired| desired.acme.failing.get(HOST).cloned())
            .await;
        assert!(
            tokio::time::Instant::now() < deadline,
            "no new certificate (failing: {failing:?}); Pebble:\n{}",
            pebble.logs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until the ingress on `https_port` serves the leaf of `chain_pem`.
async fn wait_until_served(root_pem: &str, https_port: u16, chain_pem: &str) {
    let expected = pem::parse_many(chain_pem).unwrap()[0].contents().to_vec();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let served = served_leaf(root_pem, https_port).await;
        if served.as_deref() == Ok(expected.as_slice()) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "port {https_port} never served the stored certificate: {served:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The leader's security view, as a node with no Raft seat fetches it, from
/// whichever voter leads, through the real API route. The mTLS transport
/// under it has its own tests (`tests/suite/security_integration.rs`).
async fn fetch_leader_view(
    voters: &[(Arc<CouncilNode>, std::net::SocketAddr)],
    hierarchy: &reliaburger::sesame::ca::CaHierarchy,
) -> Option<reliaburger::sesame::security_view::SecurityView> {
    use tower::ServiceExt;
    let mut leader = None;
    for (council, _) in voters {
        if council.is_leader().await {
            leader = Some(Arc::clone(council));
        }
    }
    let (leaf, _, _) = reliaburger::sesame::ca::issue_node_cert(
        "worker-4",
        reliaburger::sesame::types::SerialNumber(40),
        &hierarchy.node.signing_keypair,
        &hierarchy.node.certificate_params,
    )
    .ok()?;
    let (commands, _) = tokio::sync::mpsc::channel(1);
    let router = reliaburger::bun::api::router(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(leader?),
        None,
        Some("internal-token".into()),
        None,
        None,
        None,
        0,
        None,
    )
    .layer(axum::Extension(
        reliaburger::sesame::renewal::TlsPeerCertificate(leaf.into()),
    ));
    let response = router
        .oneshot(
            axum::http::Request::get("/v1/cluster/security-view")
                .header("authorization", "Bearer internal-token")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .ok()?;
    let body = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .ok()?;
    serde_json::from_slice(&body).ok()
}

/// #2751: a node with no Raft seat (a worker past the council's voters)
/// answers the leader's challenge and serves the certificate, from the
/// leader's security view. Pebble validates through the worker alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "run with make test-acme"]
async fn a_node_without_a_raft_seat_answers_the_challenge_and_serves_the_certificate() {
    let bin = binaries();
    let shutdown = CancellationToken::new();
    let mut voters = Vec::new();
    for id in 1..=3 {
        voters.push(tcp_node(id, &shutdown).await);
    }
    grow_to_three(&voters).await;
    // The worker's council handle never joins: no seat, no replica.
    let (worker, _) = tcp_node(4, &shutdown).await;

    // Security state, so the leader can vouch for the worker's view.
    let hierarchy =
        reliaburger::sesame::ca::generate_ca_hierarchy("acme-worker", &[42; 32]).unwrap();
    voters[0]
        .0
        .write(RaftRequest::SecurityStateInit(Box::new(
            reliaburger::sesame::types::SecurityState {
                certificate_authorities: vec![
                    hierarchy.root.ca.clone(),
                    hierarchy.node.ca.clone(),
                    hierarchy.ingress.ca.clone(),
                ],
                next_serial: 100,
                ..Default::default()
            },
        )))
        .await
        .unwrap();

    // The worker's feed: the leader's view every three seconds, slower than
    // the challenge's replication to the voters, so only the probe can tell
    // when the worker has it.
    {
        let voters = voters.clone();
        let worker = Arc::clone(&worker);
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            while !shutdown.is_cancelled() {
                if let Some(view) = fetch_leader_view(&voters, &hierarchy).await {
                    worker.adopt_leader_security_view(view).await;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
    }

    let backend_port = backend(shutdown.clone()).await;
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
            updates: worker.acme_updates(),
            wrapping_key: worker.wrapping_ikm().copied(),
        }),
        None,
        shutdown.clone(),
    )
    .await
    .unwrap();
    let (worker_http, worker_https) = (proxy.http_addr.port(), proxy.https_addr.port());
    tokio::spawn(proxy.serve());

    let pebble = Pebble::start(
        &bin,
        PebbleOptions {
            http_port: worker_http,
            validity: Duration::from_secs(3600),
        },
    )
    .await;
    let settings = AcmeSettings {
        directory: pebble.directory.clone(),
        contact: "ops@example.com".to_string(),
        directory_roots_pem: Some(pebble.directory_root_pem.clone()),
    };
    for (council, _) in &voters {
        // The leader checks the worker's ingress answers each challenge
        // before telling the CA, however long its feed takes (review M6).
        let probe = reliaburger::bun::acme::IngressProbe::new(move || {
            vec![std::net::SocketAddr::from(([127, 0, 0, 1], worker_http))]
        })
        .unwrap();
        let mut leader =
            AcmeLeader::new(Arc::clone(council), Some(settings.clone())).with_ingress_probe(probe);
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
    apply_acme_app(&voters[0].0).await;

    let issued = wait_for_certificate(&voters[0].0, None, &pebble).await;
    wait_until_served(&issuing_root, worker_https, &issued).await;
    assert_eq!(
        fetch_over_tls(&issuing_root, worker_https).await.as_deref(),
        Ok("ok")
    );
    assert!(
        !worker.holds_security_state().await,
        "the worker never had a replica"
    );

    shutdown.cancel();
    for (council, _) in &voters {
        council.shutdown().await.ok();
    }
    worker.shutdown().await.ok();
}

/// Review H1 and M2: a leader that dies mid-renewal leaves an order at the
/// CA that already names the certificate, and a challenge it never
/// withdrew. The next leader still renews: it orders again without
/// `replaces` when the CA refuses the replacement, and sweeps the leaked
/// challenge once it expires.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run with make test-acme"]
async fn a_renewal_a_dead_leader_started_still_completes() {
    let bin = binaries();
    let council = leader_council().await;
    let shutdown = CancellationToken::new();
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
    apply_acme_app(&council).await;
    let mut dead = AcmeLeader::new(Arc::clone(&council), Some(settings.clone()));
    let now = || time::OffsetDateTime::now_utc().unix_timestamp();
    for _ in 0..3 {
        dead.tick(now()).await;
    }
    let first = wait_for_certificate(&council, None, &pebble).await;
    // The dead leader's half-done renewal: an order naming the certificate,
    // never finished, and a challenge it never withdrew.
    let account = dead.account().expect("an account").clone();
    let leaf = rustls::pki_types::CertificateDer::from(
        pem::parse_many(&first).unwrap()[0].contents().to_vec(),
    );
    let replaced = instant_acme::CertificateIdentifier::try_from(&leaf)
        .unwrap()
        .into_owned();
    let identifiers = [instant_acme::Identifier::Dns(HOST.to_string())];
    let _abandoned = account
        .new_order(&instant_acme::NewOrder::new(&identifiers).replaces(replaced))
        .await
        .expect("Pebble takes the first replacement order");
    let leaked = "leakedleakedleakedleakedleakedleaked";
    council
        .write(RaftRequest::Acme(Box::new(
            reliaburger::wrapper::acme::AcmeChange::AddChallenge {
                token: leaked.to_string(),
                challenge: reliaburger::wrapper::acme::state::AcmeChallenge {
                    host: HOST.to_string(),
                    key_authorization: "stale".to_string(),
                    expires_at_unix: now() - 1,
                },
            },
        )))
        .await
        .unwrap();
    // Renewal due now: the CA's window opened and closed in the past.
    council
        .write(RaftRequest::Acme(Box::new(
            reliaburger::wrapper::acme::AcmeChange::RenewalInfo {
                host: HOST.to_string(),
                window: Some(reliaburger::wrapper::acme::state::RenewalWindow {
                    start_unix: now() - 20,
                    end_unix: now() - 10,
                }),
                next_check_unix: Some(i64::MAX),
            },
        )))
        .await
        .unwrap();

    let mut successor = AcmeLeader::new(Arc::clone(&council), Some(settings));
    for _ in 0..3 {
        successor.tick(now()).await;
    }
    let renewed = wait_for_certificate(&council, Some(&first), &pebble).await;
    assert_ne!(renewed, first);
    assert!(
        council
            .read_desired(|desired| desired.acme.challenges.is_empty())
            .await,
        "the leaked challenge was swept"
    );
    assert!(
        council
            .read_desired(|desired| desired.acme.failing.is_empty())
            .await
    );
    shutdown.cancel();
    council.shutdown().await.ok();
}

/// #3026: Pebble's ports are leased, but a process outside the test suite
/// can still take one before Pebble binds it. A start whose directory port
/// is held by someone else picks fresh ports and comes up, instead of
/// waiting 20 s for a directory that never answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run with make test-acme"]
async fn a_start_whose_port_was_taken_retries_on_fresh_ports() {
    let bin = binaries();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken_port = taken.local_addr().unwrap().port();
    let mut attempts = 0;
    let started = tokio::time::Instant::now();
    let pebble = Pebble::start_with_ports(
        &bin,
        PebbleOptions {
            http_port: bun_process::reserve_port_block(1),
            validity: Duration::from_secs(3600),
        },
        || {
            attempts += 1;
            let mut ports = PebblePorts::fresh();
            if attempts == 1 {
                ports.listen = taken_port;
            }
            ports
        },
    )
    .await;
    assert_eq!(attempts, 2, "one attempt lost its port, the next came up");
    assert!(
        !pebble.directory.contains(&format!(":{taken_port}/")),
        "the directory moved off the taken port: {}",
        pebble.directory
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the lost port was noticed, not waited out: {:?}",
        started.elapsed()
    );
    drop(taken);
}
