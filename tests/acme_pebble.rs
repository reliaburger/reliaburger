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
        Some(council.acme_updates()),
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
