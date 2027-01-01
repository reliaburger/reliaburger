//! Node renewal requires a current TLS identity and quorum-backed issuance.
//!
//! The last test drives the real `bun` binary: a node whose leaf is due
//! renews it at startup and reuses the renewed leaf after a restart.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use reliaburger::{
    council::{
        CouncilConfig, CouncilNode, CouncilNodeInfo, CouncilResponse, RaftRequest,
        log_store::MemLogStore,
        network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter},
        state_machine::CouncilStateMachine,
    },
    sesame::{
        ca, cert,
        renewal::{self, RenewalError, RenewalRequest, TlsPeerCertificate},
        types::{CaRole, Crl, CrlEntry, SecurityState, SerialNumber},
    },
};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tower::ServiceExt;

use crate::bun_process;
use bun_process::{
    BunProcess, WAIT, assert_success, reserve_address, reserve_ports, run_relish_init,
    spawn_bun_with_port_retry, wait_for_relish,
};

const IKM: [u8; 32] = [42; 32];

/// A leaf serial every council these tests start has on its CRL. No log
/// entry adds a serial to a running council's CRL (#3403): serials get there
/// in the state a council recovery restores, so the tests put theirs in the
/// state the council starts from.
const REVOKED_SERIAL: u64 = 90;

/// A CRL entry for `serial`.
fn revoked(serial: SerialNumber, issuer: CaRole) -> CrlEntry {
    CrlEntry {
        serial,
        issuer,
        revoked_at: SystemTime::now(),
        reason: "revoked before the council started".into(),
        expires_at: None,
    }
}

async fn council(hierarchy: &ca::CaHierarchy, initialise: bool) -> Arc<CouncilNode> {
    let revoked = vec![revoked(SerialNumber(REVOKED_SERIAL), CaRole::Node)];
    council_revoking(hierarchy, initialise, revoked).await
}

/// A one-member council whose CRL starts with `revoked`.
async fn council_revoking(
    hierarchy: &ca::CaHierarchy,
    initialise: bool,
    revoked: Vec<CrlEntry>,
) -> Arc<CouncilNode> {
    let network = InMemoryRaftRouter::new();
    let node = Arc::new(
        CouncilNode::new(
            1,
            CouncilConfig {
                heartbeat_interval_ms: 50,
                election_timeout_min_ms: 150,
                election_timeout_max_ms: 300,
                ..Default::default()
            },
            InMemoryRaftNetworkFactory::new(1, network.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(IKM),
        )
        .await
        .unwrap(),
    );
    network.register(1, &node).await;
    if initialise {
        node.initialize(BTreeMap::from([(
            1,
            CouncilNodeInfo::new("127.0.0.1:9000".parse().unwrap(), "node"),
        )]))
        .await
        .unwrap();
        crate::cluster_support::wait_until_leading(&node).await;
        node.write(RaftRequest::SecurityStateInit(Box::new(SecurityState {
            certificate_authorities: vec![hierarchy.root.ca.clone(), hierarchy.node.ca.clone()],
            next_serial: 100,
            crl: Crl {
                entries: revoked,
                ..Default::default()
            },
            ..Default::default()
        })))
        .await
        .unwrap();
    }
    node
}

/// Retire `node_id`, as `relish decommission-node` does. It's the one log
/// entry that changes a running council's CRL.
async fn decommission(council: &CouncilNode, node_id: &str) {
    let membership_log_id = *council.desired_state().await.last_membership.log_id();
    let response = council
        .write(RaftRequest::DecommissionNode {
            node_id: node_id.into(),
            retired_by: "token:operator".into(),
            reason: "lost stick".into(),
            retired_at_unix_ms: 1,
            membership_log_id,
        })
        .await
        .unwrap();
    assert!(
        matches!(response, CouncilResponse::NodeDecommissioned { .. }),
        "{response:?}"
    );
}

fn peer(hierarchy: &ca::CaHierarchy, serial: u64) -> TlsPeerCertificate {
    peer_named(hierarchy, "node", serial)
}

fn peer_named(hierarchy: &ca::CaHierarchy, node: &str, serial: u64) -> TlsPeerCertificate {
    let (leaf, _, _) = ca::issue_node_cert(
        node,
        SerialNumber(serial),
        &hierarchy.node.signing_keypair,
        &hierarchy.node.certificate_params,
    )
    .unwrap();
    TlsPeerCertificate(leaf.into())
}

fn request(node: &str) -> (RenewalRequest, Vec<u8>) {
    let (csr, key) = ca::create_node_csr(node).unwrap();
    (
        RenewalRequest {
            compatibility: reliaburger::compatibility::CURRENT,
            csr_b64: BASE64.encode(csr),
        },
        key,
    )
}

fn router(council: Arc<CouncilNode>, peer: Option<TlsPeerCertificate>) -> Router {
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let router = reliaburger::bun::api::router(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(council),
        None,
        Some("internal-token".into()),
        None,
        None,
        None,
        0,
        None,
    );
    match peer {
        Some(peer) => router.layer(axum::Extension(peer)),
        None => router,
    }
}

async fn post(
    router: Router,
    request: &RenewalRequest,
    token: Option<&str>,
) -> axum::response::Response {
    let mut builder = Request::post("/v1/cluster/renew").header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    router
        .oneshot(
            builder
                .body(Body::from(serde_json::to_vec(request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn get_master_key(router: Router) -> (StatusCode, serde_json::Value) {
    let response = router
        .oneshot(
            Request::get("/v1/cluster/master-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// G1: a node that just joined fetches the master key with its certificate
/// alone, and nothing else gets it.
#[tokio::test]
async fn a_member_certificate_and_only_that_gets_the_master_key() {
    let hierarchy = ca::generate_ca_hierarchy("master-key", &IKM).unwrap();
    let council = council(&hierarchy, true).await;

    let (status, body) = get_master_key(router(council.clone(), Some(peer(&hierarchy, 10)))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["master_key"], hex::encode(IKM));

    let (status, _) = get_master_key(router(council.clone(), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no client certificate");

    let foreign = peer(&ca::generate_ca_hierarchy("foreign", &IKM).unwrap(), 10);
    let (status, _) = get_master_key(router(council.clone(), Some(foreign))).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "another cluster's certificate"
    );

    let revoked = peer(&hierarchy, REVOKED_SERIAL);
    let (status, _) = get_master_key(router(council.clone(), Some(revoked))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a revoked certificate");
}

/// A node that forwards or relays a person's request presents its own
/// certificate, so the node-only routes must tell such a request from the
/// node's own: they refuse anything marked as forwarded for a person, even
/// with a valid member certificate and, for renewal, the service token.
#[tokio::test]
async fn a_request_forwarded_for_a_person_is_refused_by_node_only_routes() {
    const FORWARDED_FOR_USER: &str = "x-reliaburger-forwarded-for-user";
    let hierarchy = ca::generate_ca_hierarchy("master-key-forwarded", &IKM).unwrap();
    let council = council(&hierarchy, true).await;

    let response = router(council.clone(), Some(peer(&hierarchy, 10)))
        .oneshot(
            Request::get("/v1/cluster/master-key")
                .header(FORWARDED_FOR_USER, "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.contains(&hex::encode(IKM)), "{body}");

    let (renewal, _) = request("node");
    let response = router(council.clone(), Some(peer(&hierarchy, 10)))
        .oneshot(
            Request::post("/v1/cluster/renew")
                .header("content-type", "application/json")
                .header("authorization", "Bearer internal-token")
                .header(FORWARDED_FOR_USER, "1")
                .body(Body::from(serde_json::to_vec(&renewal).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::FORBIDDEN, "renewal: {body}");
    // Renewal has other 403s (no certificate, a bad identity); this one must
    // be the node-only refusal.
    assert!(
        body.contains("this route answers nodes only"),
        "renewal: {body}"
    );

    // The node's own request, unmarked, still gets the key.
    let (status, body) = get_master_key(router(council.clone(), Some(peer(&hierarchy, 10)))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["master_key"], hex::encode(IKM));
    council.shutdown().await.unwrap();
}

/// G1: a retired node's certificate gets no master key, even one that was
/// never revoked. Retirement is by node id, so this is what stops a node
/// that was decommissioned, but kept a valid leaf, fetching the key again.
#[tokio::test]
async fn a_retired_node_gets_no_master_key_even_with_an_unrevoked_certificate() {
    use reliaburger::council::CouncilResponse;

    let hierarchy = ca::generate_ca_hierarchy("master-key-retired", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    // A worker, not the council's own voter, which can't be retired.
    let worker = |serial| {
        let (leaf, _, _) = ca::issue_node_cert(
            "old-worker",
            SerialNumber(serial),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        TlsPeerCertificate(leaf.into())
    };
    let (status, _) = get_master_key(router(council.clone(), Some(worker(10)))).await;
    assert_eq!(status, StatusCode::OK, "before retirement");

    let membership_log_id = *council.metrics().borrow().membership_config.log_id();
    assert!(matches!(
        council
            .write(RaftRequest::DecommissionNode {
                node_id: "old-worker".into(),
                retired_by: "operator".into(),
                reason: "replaced".into(),
                retired_at_unix_ms: 30,
                membership_log_id
            })
            .await
            .unwrap(),
        CouncilResponse::NodeDecommissioned { .. }
    ));

    // Serial 11 was never issued before, let alone revoked: only the
    // retirement can refuse it.
    let security = council.security_state().await;
    assert!(
        security
            .crl
            .entries
            .iter()
            .all(|entry| entry.serial != SerialNumber(11))
    );
    for serial in [10, 11] {
        // The router's retired-peer layer refuses before the handler's own
        // check, in plain text, so read the body as it comes.
        let response = router(council.clone(), Some(worker(serial)))
            .oneshot(
                Request::get("/v1/cluster/master-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::FORBIDDEN, "serial {serial}: {body}");
        assert!(
            body.contains("node identity is retired"),
            "serial {serial}: {body}"
        );
        assert!(!body.contains(&hex::encode(IKM)), "serial {serial}: {body}");
    }
    council.shutdown().await.unwrap();
}

/// Three voters holding the master key, with `hierarchy` as their CA, once
/// one of them leads and every member has applied the security state.
/// Returns the members, the router that carries their Raft traffic and the
/// leader's index.
async fn three_members(
    hierarchy: &ca::CaHierarchy,
) -> (Vec<Arc<CouncilNode>>, InMemoryRaftRouter, usize) {
    let network = InMemoryRaftRouter::new();
    let mut members = Vec::new();
    let mut infos = BTreeMap::new();
    for id in 1..=3u64 {
        let node = Arc::new(
            CouncilNode::new(
                id,
                // The tests take the leader once, so a starved heartbeat
                // mustn't end an election timeout and depose it (#2801).
                CouncilConfig {
                    heartbeat_interval_ms: 50,
                    election_timeout_min_ms: 1000,
                    election_timeout_max_ms: 2000,
                    ..Default::default()
                },
                InMemoryRaftNetworkFactory::new(id, network.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                Some(IKM),
            )
            .await
            .unwrap(),
        );
        network.register(id, &node).await;
        infos.insert(
            id,
            CouncilNodeInfo::new(
                format!("127.0.0.1:{}", 9000 + id).parse().unwrap(),
                format!("member-{id}"),
            ),
        );
        members.push(node);
    }
    members[0].initialize(infos).await.unwrap();
    let leader = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            for (index, member) in members.iter().enumerate() {
                if member.is_leader().await {
                    return index;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no member was elected");
    members[leader]
        .write(RaftRequest::SecurityStateInit(Box::new(SecurityState {
            certificate_authorities: vec![hierarchy.root.ca.clone(), hierarchy.node.ca.clone()],
            next_serial: 100,
            ..Default::default()
        })))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        for member in &members {
            while member
                .security_state()
                .await
                .certificate_authorities
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    })
    .await
    .expect("a member never applied the security state");
    (members, network, leader)
}

/// The master-key handout checks the caller against the confirmed security
/// state, as renewal does. A member whose replica hasn't caught up can't
/// confirm it, so it refuses even a certificate its own replica would still
/// accept. Only the leader answers, and it applies every retirement it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_master_key_is_handed_out_only_against_the_confirmed_security_state() {
    let hierarchy = ca::generate_ca_hierarchy("master-key-confirmed", &IKM).unwrap();
    let (members, network, leader) = three_members(&hierarchy).await;
    let behind = (0..3).find(|index| *index != leader).unwrap();
    let behind_id = behind as u64 + 1;

    // The normal join path: the leader hands a member's certificate the key.
    let (status, body) =
        get_master_key(router(members[leader].clone(), Some(peer(&hierarchy, 10)))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["master_key"], hex::encode(IKM));

    // Cut one member off from replication, then retire the node the
    // certificate names. The other two are still a quorum, so the retirement
    // commits without it.
    for other in (1..=3u64).filter(|other| *other != behind_id) {
        network.partition(behind_id, other).await;
    }
    decommission(&members[leader], "node").await;
    // So the cut-off member's own replica would still accept the certificate.
    assert!(
        members[behind]
            .security_state()
            .await
            .crl
            .retired_nodes
            .is_empty(),
        "the cut-off member mustn't have seen the retirement"
    );

    let (status, body) =
        get_master_key(router(members[behind].clone(), Some(peer(&hierarchy, 10)))).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a member that can't confirm the security state refuses: {body}"
    );
    assert_ne!(body["master_key"], hex::encode(IKM));

    let (status, body) =
        get_master_key(router(members[leader].clone(), Some(peer(&hierarchy, 10)))).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the leader applies it: {body}"
    );

    // Another node's certificate still gets the key from the leader.
    let other = peer_named(&hierarchy, "other", 11);
    let (status, body) = get_master_key(router(members[leader].clone(), Some(other))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["master_key"], hex::encode(IKM));

    network.heal().await;
    for member in members {
        member.shutdown().await.unwrap();
    }
}

/// #1508: the renewed leaf names the address the request came from, as an
/// IP SAN a strict client can check when it connects by address. A request
/// from loopback names no machine, so its leaf names no address.
#[tokio::test]
async fn a_renewed_leaf_names_the_address_the_request_came_from() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    for (source, named) in [
        (
            "10.0.0.9:51000",
            vec!["10.0.0.9".parse::<std::net::IpAddr>().unwrap()],
        ),
        ("127.0.0.1:51000", vec![]),
    ] {
        let source: std::net::SocketAddr = source.parse().unwrap();
        let router = router(Arc::clone(&council), Some(peer(&hierarchy, 10)))
            .layer(axum::Extension(axum::extract::ConnectInfo(source)));
        let (request, _) = request("node");
        let response = post(router, &request, Some("internal-token")).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK, "{source}");
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let bundle: reliaburger::sesame::join::JoinBundle = serde_json::from_slice(&body).unwrap();
        let leaf = BASE64.decode(&bundle.certificate_b64).unwrap();
        assert_eq!(ca::ip_sans(&leaf), named, "{source}");
    }
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn renewal_allocates_distinct_committed_serials_and_keeps_the_requesters_key() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    let peer = peer(&hierarchy, 10);
    let (first, first_key) = request("node");
    let (second, second_key) = request("node");
    let (one, two) = tokio::join!(
        renewal::issue_renewal(&council, &peer, &first, ca::NODE_LEAF_LIFETIME, None),
        renewal::issue_renewal(&council, &peer, &second, ca::NODE_LEAF_LIFETIME, None)
    );
    let one = one.unwrap();
    let two = two.unwrap();
    assert_ne!(one.serial, two.serial);
    assert_eq!(council.security_state().await.next_serial, 102);
    for (bundle, key) in [(one, first_key), (two, second_key)] {
        let identity = bundle.into_identity(key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        reliaburger::sesame::identity_store::save(dir.path(), &identity).unwrap();
        assert_eq!(identity.node_id, "node");
        assert_eq!(identity.node_ca_der, hierarchy.node.ca.certificate_der);
    }
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn renewal_refuses_mismatched_csr_and_foreign_or_revoked_peer_before_allocating() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    let valid = peer(&hierarchy, 10);
    let (wrong, _) = request("different-node");
    assert!(matches!(
        renewal::issue_renewal(&council, &valid, &wrong, ca::NODE_LEAF_LIFETIME, None).await,
        Err(RenewalError::Request(_))
    ));
    let (request, _) = request("node");
    let foreign = peer(&ca::generate_ca_hierarchy("foreign", &IKM).unwrap(), 10);
    assert!(matches!(
        renewal::issue_renewal(&council, &foreign, &request, ca::NODE_LEAF_LIFETIME, None).await,
        Err(RenewalError::Identity(_))
    ));
    let revoked = peer(&hierarchy, REVOKED_SERIAL);
    assert!(matches!(
        renewal::issue_renewal(&council, &revoked, &request, ca::NODE_LEAF_LIFETIME, None).await,
        Err(RenewalError::Identity(_))
    ));
    assert_eq!(council.security_state().await.next_serial, 100);
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn renewal_requires_both_system_auth_and_tls_identity_and_rechecks_existing_connections() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    // Not the council's one member, which a decommission can't retire.
    let peer = peer_named(&hierarchy, "worker", 10);
    let (request, _) = request("worker");
    let with_peer = router(council.clone(), Some(peer));
    assert_eq!(
        post(with_peer.clone(), &request, None).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            router(council.clone(), None),
            &request,
            Some("internal-token")
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(with_peer.clone(), &request, Some("internal-token"))
            .await
            .status(),
        StatusCode::OK
    );
    // The node is retired after its connection was established.
    decommission(&council, "worker").await;
    assert_eq!(
        post(with_peer, &request, Some("internal-token"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn renewal_refuses_a_member_without_current_quorum_authority() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, false).await;
    let (request, _) = request("node");
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        renewal::issue_renewal(
            &council,
            &peer(&hierarchy, 10),
            &request,
            ca::NODE_LEAF_LIFETIME,
            None,
        ),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(RenewalError::Unavailable(_))));
    assert_eq!(council.security_state().await.next_serial, 0);
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn renewal_rejects_an_expired_leaf_even_when_the_connection_used_to_be_valid() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.subject_alt_names = vec![rcgen::SanType::URI(
        ca::node_spiffe_uri("node").try_into().unwrap(),
    )];
    params.serial_number = Some(10u64.into());
    params.not_before = time::OffsetDateTime::now_utc() - time::Duration::seconds(90);
    params.not_after = time::OffsetDateTime::now_utc() - time::Duration::seconds(5);
    let issuer = rcgen::Issuer::from_params(
        &hierarchy.node.certificate_params,
        &hierarchy.node.signing_keypair,
    );
    let leaf = params.signed_by(&key, &issuer).unwrap();
    assert!(cert::check_validity(leaf.der()).is_err());
    let (request, _) = request("node");
    let peer = TlsPeerCertificate(leaf.der().clone());
    assert!(matches!(
        renewal::issue_renewal(&council, &peer, &request, ca::NODE_LEAF_LIFETIME, None).await,
        Err(RenewalError::Identity(_))
    ));
    assert_eq!(council.security_state().await.next_serial, 100);
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn renewal_refuses_malformed_or_incompatible_requests_without_spending_serials() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    let valid = peer(&hierarchy, 10);
    for csr_b64 in [
        "not base64".to_string(),
        BASE64.encode(b"not a CSR"),
        "A".repeat(16 * 1024 + 1),
    ] {
        let malformed = RenewalRequest {
            compatibility: reliaburger::compatibility::CURRENT,
            csr_b64,
        };
        assert!(matches!(
            renewal::issue_renewal(&council, &valid, &malformed, ca::NODE_LEAF_LIFETIME, None)
                .await,
            Err(RenewalError::Request(_))
        ));
    }
    let (request, _) = request("node");
    let mut old_protocol = request.clone();
    old_protocol.compatibility.protocol = 0;
    assert!(matches!(
        renewal::issue_renewal(
            &council,
            &valid,
            &old_protocol,
            ca::NODE_LEAF_LIFETIME,
            None
        )
        .await,
        Err(RenewalError::Request(_))
    ));
    let mut incompatible = serde_json::to_value(&request).unwrap();
    // An absent required compatibility field must fail deserialisation.
    incompatible
        .as_object_mut()
        .unwrap()
        .remove("compatibility");
    assert!(serde_json::from_value::<RenewalRequest>(incompatible).is_err());
    let mut oversized = request;
    oversized.csr_b64 = "A".repeat(16 * 1024 + 1);
    assert_eq!(
        post(
            router(council.clone(), Some(valid)),
            &oversized,
            Some("internal-token")
        )
        .await
        .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(council.security_state().await.next_serial, 100);
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn renewal_refuses_revoked_node_and_root_issuers() {
    for role in [CaRole::Node, CaRole::Root] {
        let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
        let issuer_serial = match role {
            CaRole::Node => hierarchy.node.ca.serial,
            _ => hierarchy.root.ca.serial,
        };
        let council = council_revoking(&hierarchy, true, vec![revoked(issuer_serial, role)]).await;
        assert_eq!(
            council
                .security_state()
                .await
                .active_ca(role)
                .unwrap()
                .serial,
            issuer_serial
        );
        let (request, _) = request("node");
        assert!(matches!(
            renewal::issue_renewal(
                &council,
                &peer(&hierarchy, 10),
                &request,
                ca::NODE_LEAF_LIFETIME,
                None
            )
            .await,
            Err(RenewalError::Identity(_))
        ));
        assert_eq!(council.security_state().await.next_serial, 100);
        council.shutdown().await.unwrap();
    }
}

fn worker_identity(
    hierarchy: &ca::CaHierarchy,
    serial: u64,
    due: bool,
) -> reliaburger::sesame::identity_store::NodeIdentity {
    if due {
        return windowed_identity(hierarchy, serial, -300, 120);
    }
    let (certificate_der, private_key_der, _) = ca::issue_node_cert(
        "node",
        SerialNumber(serial),
        &hierarchy.node.signing_keypair,
        &hierarchy.node.certificate_params,
    )
    .unwrap();
    identity_from(hierarchy, serial, certificate_der, private_key_der)
}

/// A leaf whose signed window runs from `not_before_secs` to `not_after_secs`
/// relative to now, so a test can place the renewal midpoint precisely.
fn windowed_identity(
    hierarchy: &ca::CaHierarchy,
    serial: u64,
    not_before_secs: i64,
    not_after_secs: i64,
) -> reliaburger::sesame::identity_store::NodeIdentity {
    let (certificate_der, private_key_der) = {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::default();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            ca::node_spiffe_uri("node").try_into().unwrap(),
        )];
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];
        params.serial_number = Some(serial.into());
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now + time::Duration::seconds(not_before_secs);
        params.not_after = now + time::Duration::seconds(not_after_secs);
        let issuer = rcgen::Issuer::from_params(
            &hierarchy.node.certificate_params,
            &hierarchy.node.signing_keypair,
        );
        (
            params.signed_by(&key, &issuer).unwrap().der().to_vec(),
            key.serialize_der(),
        )
    };
    identity_from(hierarchy, serial, certificate_der, private_key_der)
}

fn identity_from(
    hierarchy: &ca::CaHierarchy,
    serial: u64,
    certificate_der: Vec<u8>,
    private_key_der: Vec<u8>,
) -> reliaburger::sesame::identity_store::NodeIdentity {
    reliaburger::sesame::identity_store::NodeIdentity {
        node_id: "node".into(),
        certificate_der,
        private_key_der,
        serial: SerialNumber(serial),
        ca_generation: 0,
        trust: reliaburger::sesame::trust::TrustSet::single(
            hierarchy.node.ca.certificate_der.clone(),
            hierarchy.root.ca.certificate_der.clone(),
        ),
        node_ca_der: hierarchy.node.ca.certificate_der.clone(),
        root_ca_der: hierarchy.root.ca.certificate_der.clone(),
        not_before: SystemTime::UNIX_EPOCH,
        not_after: SystemTime::UNIX_EPOCH,
    }
}

struct WorkerFixture {
    council: Arc<CouncilNode>,
    live: reliaburger::sesame::credentials::LiveNodeIdentity,
    directory: tempfile::TempDir,
    tasks: tokio::task::JoinSet<()>,
    shutdown: tokio_util::sync::CancellationToken,
    mode: Arc<std::sync::atomic::AtomicU8>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    address: std::net::SocketAddr,
}

impl Drop for WorkerFixture {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.tasks.abort_all();
    }
}

impl WorkerFixture {
    async fn new(hierarchy: &ca::CaHierarchy, due: bool) -> Self {
        Self::with_leader_lifetime(hierarchy, due, None).await
    }

    /// `leader_lifetime` mirrors the leader's `leaf_lifetime_override_secs`.
    async fn with_leader_lifetime(
        hierarchy: &ca::CaHierarchy,
        due: bool,
        leader_lifetime: Option<Duration>,
    ) -> Self {
        use reliaburger::sesame::{credentials::LiveNodeIdentity, identity_store, mtls};
        use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
        let council = council(hierarchy, true).await;
        let directory = tempfile::tempdir().unwrap();
        identity_store::save(directory.path(), &worker_identity(hierarchy, 10, due)).unwrap();
        let live = LiveNodeIdentity::load(directory.path()).unwrap();
        let mode = Arc::new(AtomicU8::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let route_mode = mode.clone();
        let route_calls = calls.clone();
        let app = match leader_lifetime {
            Some(lifetime) => router(council.clone(), None)
                .layer(axum::Extension(renewal::NodeLeafLifetime(lifetime))),
            None => router(council.clone(), None),
        };
        let app = app.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let mode = route_mode.clone();
                let calls = route_calls.clone();
                async move {
                    use axum::response::IntoResponse;
                    calls.fetch_add(1, Ordering::SeqCst);
                    match mode.load(Ordering::SeqCst) {
                        1 => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        2 => (StatusCode::TEMPORARY_REDIRECT, [("location", "/leak")])
                            .into_response(),
                        3 => std::future::pending().await,
                        4 => (StatusCode::OK, "not a renewal bundle").into_response(),
                        5 => {
                            let response = next.run(request).await;
                            assert_eq!(response.status(), StatusCode::OK);
                            let body = axum::body::to_bytes(response.into_body(), 65536)
                                .await
                                .unwrap();
                            let mut value: serde_json::Value =
                                serde_json::from_slice(&body).unwrap();
                            // Valid bundle plus an ignored field: without the response
                            // limit this would install successfully instead of refusing.
                            value["padding"] = serde_json::Value::String("x".repeat(65536));
                            axum::Json(value).into_response()
                        }
                        _ => next.run(request).await,
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(
            mtls::build_live_api_server_config(&live, mtls::CrlHandle::default()).unwrap(),
        );
        let shutdown = tokio_util::sync::CancellationToken::new();
        let stop = shutdown.clone();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = connections.join_next(), if !connections.is_empty() => {},
                    accepted = listener.accept() => {
                        let (tcp, _) = accepted.unwrap();
                        let acceptor = acceptor.clone(); let app = app.clone();
                        connections.spawn(async move {
                            let tls = acceptor.accept(tcp).await.unwrap();
                            let leaf = tls.get_ref().1.peer_certificates().unwrap()[0].clone();
                            let service = app.layer(axum::Extension(TlsPeerCertificate(leaf)));
                            let _ = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                                .serve_connection(hyper_util::rt::TokioIo::new(tls), hyper_util::service::TowerToHyperService::new(service)).await;
                        });
                    }
                }
            }
        });
        Self {
            council,
            live,
            directory,
            tasks,
            shutdown,
            mode,
            calls,
            address,
        }
    }

    fn start(&mut self) -> reliaburger::sesame::renewal_worker::RenewalMonitor {
        self.start_with_ceiling(None)
    }

    /// `ceiling` mirrors this node's own `leaf_lifetime_override_secs`.
    fn start_with_ceiling(
        &mut self,
        ceiling: Option<Duration>,
    ) -> reliaburger::sesame::renewal_worker::RenewalMonitor {
        let (worker, monitor) = reliaburger::sesame::renewal_worker::NodeRenewalWorker::new(
            self.live.clone(),
            reliaburger::sesame::mtls::CrlHandle::default(),
            "internal-token",
        )
        .unwrap();
        let worker = match ceiling {
            Some(ceiling) => worker.with_leaf_lifetime_ceiling(ceiling),
            None => worker,
        };
        // Several tests drive two or three failures in a row. None asserts the
        // spacing, so the production five-second pause only adds wall time.
        let worker = worker.with_retry_delay(Duration::from_millis(200));
        let council = self.council.clone();
        let stop = self.shutdown.clone();
        let address = self.address;
        self.tasks.spawn(async move {
            worker
                .run(
                    council,
                    Arc::new(tokio::sync::RwLock::new(Vec::new())),
                    address,
                    stop,
                )
                .await;
        });
        monitor
    }
}

async fn wait_for_condition(mut condition: impl FnMut() -> bool) {
    // A hang guard: a busy host only slows the worker (#2955).
    tokio::time::timeout(Duration::from_secs(30), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn worker_waits_until_midpoint_then_retries_failed_persistence_without_publishing() {
    use reliaburger::sesame::{identity_store, renewal_worker::RenewalState};
    use std::sync::atomic::Ordering;
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let mut fixture = WorkerFixture::new(&hierarchy, false).await;
    let monitor = fixture.start();
    wait_for_condition(|| monitor.state() == RenewalState::Valid).await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
    fixture
        .live
        .replace(
            worker_identity(&hierarchy, 20, true),
            &reliaburger::sesame::trust::TrustSet::from_state(
                &*fixture.council.security_state().await,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let key = fixture.directory.path().join("node.key");
    std::fs::remove_file(&key).unwrap();
    std::fs::create_dir(&key).unwrap();
    wait_for_condition(|| monitor.state() == RenewalState::Retrying).await;
    assert_eq!(fixture.live.snapshot().serial, SerialNumber(20));
    assert_eq!(
        identity_store::load(fixture.directory.path())
            .unwrap()
            .unwrap()
            .serial,
        SerialNumber(20)
    );
    std::fs::remove_dir(&key).unwrap();
    wait_for_condition(|| {
        fixture.live.snapshot().serial.0 >= 100 && monitor.state() == RenewalState::Valid
    })
    .await;
    assert_eq!(
        fixture.live.snapshot().serial,
        identity_store::load(fixture.directory.path())
            .unwrap()
            .unwrap()
            .serial
    );
    fixture.shutdown.cancel();
    wait_for_condition(|| monitor.state() == RenewalState::Stopped).await;
    fixture.council.shutdown().await.unwrap();
}

const YEAR_SECS: i64 = 365 * 24 * 3600;

/// Signed window of the live leaf: the configured lifetime plus the backdate.
fn live_window(fixture: &WorkerFixture) -> Duration {
    let current = fixture.live.snapshot();
    current
        .not_after
        .duration_since(current.not_before)
        .unwrap()
}

#[tokio::test]
async fn renewal_endpoint_signs_with_the_leaders_configured_lifetime() {
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    let (request, key) = request("node");
    let app = router(council.clone(), Some(peer(&hierarchy, 10))).layer(axum::Extension(
        renewal::NodeLeafLifetime(Duration::from_secs(3600)),
    ));
    let response = post(app, &request, Some("internal-token")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    let bundle: reliaburger::sesame::join::JoinBundle = serde_json::from_slice(&body).unwrap();
    let identity = bundle.into_identity(key).unwrap();
    let directory = tempfile::tempdir().unwrap();
    reliaburger::sesame::identity_store::save(directory.path(), &identity).unwrap();
    let saved = reliaburger::sesame::identity_store::load(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.not_after.duration_since(saved.not_before).unwrap(),
        Duration::from_secs(3600) + ca::CLOCK_SKEW_BACKDATE
    );
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_renews_a_short_override_leaf_at_its_midpoint() {
    use reliaburger::sesame::renewal_worker::RenewalState;
    use std::sync::atomic::Ordering;
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let override_lifetime = Duration::from_secs(600);
    let mut fixture =
        WorkerFixture::with_leader_lifetime(&hierarchy, false, Some(override_lifetime)).await;
    // Exactly the window a 600 s override signs (600 s plus the 300 s
    // backdate), issued long enough ago that its midpoint is 15 s away:
    // room for a coverage build on a busy host to finish the setup below
    // before it (#2955). X.509 keeps whole seconds, so the leaf's validity
    // can't run on a test clock.
    fixture
        .live
        .replace(
            windowed_identity(&hierarchy, 20, -435, 465),
            &reliaburger::sesame::trust::TrustSet::from_state(
                &*fixture.council.security_state().await,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let monitor = fixture.start_with_ceiling(Some(override_lifetime));
    // The midpoint the worker computes, from the leaf as signed: X.509
    // keeps whole seconds, so it isn't exactly 15 s after the call above.
    let installed = fixture.live.snapshot();
    let midpoint = installed.not_before
        + installed
            .not_after
            .duration_since(installed.not_before)
            .unwrap()
            / 2;
    wait_for_condition(|| monitor.state() == RenewalState::Valid).await;
    // Watch the worker up to the midpoint. The worker reads its clock
    // before it counts a call, so a call counted before our clock read
    // was decided before the midpoint too. Only those samples are checked:
    // a loaded host that spends the margin on setup shortens the watch
    // instead of passing for an early renewal (#2008).
    let mut checked = 0;
    loop {
        let calls = fixture.calls.load(Ordering::SeqCst);
        let serial = fixture.live.snapshot().serial;
        if std::time::SystemTime::now() >= midpoint {
            break;
        }
        assert_eq!(calls, 0, "renewed before the midpoint");
        assert_eq!(serial, SerialNumber(20));
        checked += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        checked > 0,
        "setup ran past the leaf's midpoint before the worker could be watched"
    );
    wait_for_condition(|| {
        fixture.live.snapshot().serial.0 >= 100 && monitor.state() == RenewalState::Valid
    })
    .await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    // The leader signed the replacement with its override, so the next
    // midpoint is 150 s away and the worker goes quiet again.
    assert_eq!(
        live_window(&fixture),
        override_lifetime + ca::CLOCK_SKEW_BACKDATE
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(monitor.state(), RenewalState::Valid);
    fixture.shutdown.cancel();
    fixture.council.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_replaces_a_year_long_leaf_once_half_its_ceiling_has_passed() {
    use reliaburger::sesame::renewal_worker::RenewalState;
    use std::sync::atomic::Ordering;
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let override_lifetime = Duration::from_secs(3600);
    // A node that already holds a one-year leaf when the override is added
    // must not wait six months for its first short renewal. This one was
    // issued 2,000 s ago, past the 1,950 s midpoint of an hour-long leaf.
    let mut fixture =
        WorkerFixture::with_leader_lifetime(&hierarchy, false, Some(override_lifetime)).await;
    fixture
        .live
        .replace(
            windowed_identity(&hierarchy, 20, -2000, YEAR_SECS),
            &reliaburger::sesame::trust::TrustSet::from_state(
                &*fixture.council.security_state().await,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let monitor = fixture.start_with_ceiling(Some(override_lifetime));
    wait_for_condition(|| {
        fixture.live.snapshot().serial.0 >= 100 && monitor.state() == RenewalState::Valid
    })
    .await;
    assert_eq!(
        live_window(&fixture),
        override_lifetime + ca::CLOCK_SKEW_BACKDATE
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    fixture.shutdown.cancel();
    fixture.council.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_does_not_spin_when_the_leader_signs_longer_than_its_ceiling() {
    use reliaburger::sesame::renewal_worker::RenewalState;
    use std::sync::atomic::Ordering;
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    // Nodes disagree: this node carries the override, the leader doesn't.
    let mut fixture = WorkerFixture::with_leader_lifetime(&hierarchy, false, None).await;
    fixture
        .live
        .replace(
            windowed_identity(&hierarchy, 20, -2000, YEAR_SECS),
            &reliaburger::sesame::trust::TrustSet::from_state(
                &*fixture.council.security_state().await,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let monitor = fixture.start_with_ceiling(Some(Duration::from_secs(3600)));
    wait_for_condition(|| {
        fixture.live.snapshot().serial.0 >= 100 && monitor.state() == RenewalState::Valid
    })
    .await;
    // The leader's one-year leaf wins, and the node's next renewal is half
    // its own ceiling away, not the next one-second tick.
    assert!(live_window(&fixture) > Duration::from_secs(364 * 24 * 3600));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(monitor.state(), RenewalState::Valid);
    fixture.shutdown.cancel();
    fixture.council.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_refuses_redirects_then_recovers_from_a_retryable_member() {
    use reliaburger::sesame::renewal_worker::RenewalState;
    use std::sync::atomic::Ordering;
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let mut fixture = WorkerFixture::new(&hierarchy, true).await;
    fixture.mode.store(2, Ordering::SeqCst);
    let monitor = fixture.start();
    wait_for_condition(|| monitor.state() == RenewalState::Retrying).await;
    assert_eq!(fixture.live.snapshot().serial, SerialNumber(10));
    assert_eq!(fixture.council.security_state().await.next_serial, 100);
    assert_eq!(
        fixture.calls.load(Ordering::SeqCst),
        1,
        "the client followed a redirect"
    );
    fixture.mode.store(1, Ordering::SeqCst);
    wait_for_condition(|| fixture.calls.load(Ordering::SeqCst) >= 2).await;
    assert_eq!(fixture.live.snapshot().serial, SerialNumber(10));
    fixture.mode.store(0, Ordering::SeqCst);
    wait_for_condition(|| fixture.live.snapshot().serial.0 >= 100).await;
    fixture.shutdown.cancel();
    wait_for_condition(|| monitor.state() == RenewalState::Stopped).await;
    fixture.council.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_shutdown_cancels_an_inflight_request_and_exposes_stopped_health() {
    use reliaburger::sesame::renewal_worker::RenewalState;
    use std::sync::atomic::Ordering;
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let mut fixture = WorkerFixture::new(&hierarchy, true).await;
    fixture.mode.store(3, Ordering::SeqCst);
    let monitor = fixture.start();
    wait_for_condition(|| fixture.calls.load(Ordering::SeqCst) > 0).await;
    assert_eq!(monitor.state(), RenewalState::Renewing);
    fixture.shutdown.cancel();
    // The request it cancels would time out by itself after 10 s; 5 s tells
    // the two apart and leaves a busy host room (#2955).
    tokio::time::timeout(Duration::from_secs(5), async {
        while monitor.state() != RenewalState::Stopped {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.live.snapshot().serial, SerialNumber(10));
    fixture.council.shutdown().await.unwrap();
}

#[tokio::test]
async fn diagnostics_does_not_report_a_stopped_renewal_owner_as_healthy() {
    use reliaburger::bun::diagnostics::{DiagnosticSource, LocalDiagnosticSnapshot};
    use reliaburger::sesame::{
        credentials::LiveNodeIdentity, identity_store, mtls::CrlHandle,
        renewal_worker::NodeRenewalWorker,
    };
    let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    let dir = tempfile::tempdir().unwrap();
    identity_store::save(dir.path(), &worker_identity(&hierarchy, 10, false)).unwrap();
    let live = LiveNodeIdentity::load(dir.path()).unwrap();
    let (worker, monitor) =
        NodeRenewalWorker::new(live.clone(), CrlHandle::default(), "internal-token").unwrap();
    let app = router(council.clone(), None)
        .layer(axum::Extension(live))
        .layer(axum::Extension(monitor));
    let mut worker = Some(worker);
    for (label, automatic) in [("starting", true), ("stopped", false)] {
        if !automatic {
            drop(worker.take());
        }
        let response = app
            .clone()
            .oneshot(Request::get("/v1/diagnostics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let snapshot: LocalDiagnosticSnapshot = serde_json::from_slice(&bytes).unwrap();
        let DiagnosticSource::Available { value, .. } = snapshot.certificates else {
            panic!("missing node certificate");
        };
        assert_eq!(value[0].rotation_state, label);
        assert_eq!(value[0].automatic_rotation, automatic);
    }
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn worker_keeps_its_identity_after_malformed_or_oversized_success_responses() {
    use reliaburger::sesame::{identity_store, renewal_worker::RenewalState};
    use std::sync::atomic::Ordering;
    for mode in [4, 5] {
        let hierarchy = ca::generate_ca_hierarchy("renewal", &IKM).unwrap();
        let mut fixture = WorkerFixture::new(&hierarchy, true).await;
        fixture.mode.store(mode, Ordering::SeqCst);
        let monitor = fixture.start();
        wait_for_condition(|| monitor.state() == RenewalState::Retrying).await;
        assert_eq!(fixture.live.snapshot().serial, SerialNumber(10));
        assert_eq!(
            identity_store::load(fixture.directory.path())
                .unwrap()
                .unwrap()
                .serial,
            SerialNumber(10)
        );
        fixture.shutdown.cancel();
        fixture.council.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn decommission_rejects_existing_connections_and_requires_fresh_enrolment() {
    use reliaburger::council::CouncilResponse;
    let hierarchy = ca::generate_ca_hierarchy("retirement", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    let (leaf, _, _) = ca::issue_node_cert(
        "old-worker",
        SerialNumber(10),
        &hierarchy.node.signing_keypair,
        &hierarchy.node.certificate_params,
    )
    .unwrap();
    let peer = TlsPeerCertificate(leaf.into());
    let (old_request, _) = request("old-worker");
    let connected = router(council.clone(), Some(peer.clone()));
    assert_eq!(
        post(connected.clone(), &old_request, Some("internal-token"))
            .await
            .status(),
        StatusCode::OK
    );
    let membership_log_id = *council.metrics().borrow().membership_config.log_id();
    assert!(matches!(
        council
            .write(RaftRequest::DecommissionNode {
                node_id: "old-worker".into(),
                retired_by: "operator".into(),
                reason: "externally fenced".into(),
                retired_at_unix_ms: 30,
                membership_log_id
            })
            .await
            .unwrap(),
        CouncilResponse::NodeDecommissioned { .. }
    ));
    let serial = council.security_state().await.next_serial;
    assert_eq!(
        post(connected, &old_request, Some("internal-token"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(matches!(
        renewal::issue_renewal(&council, &peer, &old_request, ca::NODE_LEAF_LIFETIME, None).await,
        Err(RenewalError::Identity(_))
    ));
    assert_eq!(council.security_state().await.next_serial, serial);
    let state = council.security_state_linearizable().await.unwrap();
    let old_csr = BASE64.decode(&old_request.csr_b64).unwrap();
    assert!(matches!(
        reliaburger::sesame::join::sign_join_csr(
            &old_csr,
            "old-worker",
            SerialNumber(serial),
            ca::NODE_LEAF_LIFETIME,
            &state,
            &IKM,
            None
        ),
        Err(reliaburger::sesame::join::JoinError::NodeRetired)
    ));
    let (token_text, token) =
        reliaburger::sesame::join::create_join_token(Duration::from_secs(60), "replacement-worker")
            .unwrap();
    council
        .write(RaftRequest::CreateJoinToken(token.clone()))
        .await
        .unwrap();
    let state = council.security_state_linearizable().await.unwrap();
    assert!(
        reliaburger::sesame::join::check_join_token(&token_text, "replacement-worker", &state)
            .is_ok()
    );
    let issued_serial = match council
        .write(RaftRequest::ConsumeJoinTokenForIssue {
            token_hash: token.token_hash,
        })
        .await
        .unwrap()
    {
        CouncilResponse::JoinTokenConsumed { serial } => serial,
        other => panic!("unexpected join result: {other:?}"),
    };
    let (csr, private_key) = ca::create_node_csr("replacement-worker").unwrap();
    let fresh = reliaburger::sesame::join::sign_join_csr(
        &csr,
        "replacement-worker",
        SerialNumber(issued_serial),
        ca::NODE_LEAF_LIFETIME,
        &state,
        &IKM,
        None,
    )
    .unwrap();
    let enrolled = reliaburger::sesame::join::JoinBundle::from_result(&fresh)
        .into_identity(private_key)
        .unwrap();
    assert_eq!(enrolled.node_id, "replacement-worker");
    council.shutdown().await.unwrap();
}

#[test]
fn secure_bun_renews_a_due_node_leaf_and_reuses_it_after_restart() {
    use reliaburger::sesame::{bootstrap, ca, crypto, identity_store, types::CaRole};
    let root = tempfile::tempdir().unwrap();
    let cluster_dir = root.path().join("cluster");
    assert_success(
        &run_relish_init(&cluster_dir, "renewal-startup", "node-01"),
        "initialise renewal fixture",
    );
    let node_path = cluster_dir.join("reliaburger.toml");
    let mut node = reliaburger::config::NodeConfig::from_file(&node_path).unwrap();
    node.node.name = Some("node-01".into());
    node.network.advertise_address = Some("127.0.0.1".into());
    node.storage.data = root.path().join("data");
    node.storage.images = root.path().join("images");
    node.storage.logs = root.path().join("logs");
    node.storage.metrics = root.path().join("metrics");
    node.storage.volumes = root.path().join("volumes");
    node.images.registry_port = 0;
    let identity_dir = node.security.identity_dir.as_ref().unwrap().clone();
    let mut identity = identity_store::load(&identity_dir).unwrap().unwrap();
    let original_serial = identity.serial;
    let master =
        bootstrap::load_master_key(node.security.master_key_path.as_ref().unwrap()).unwrap();
    let state =
        bootstrap::load_bootstrap_state(node.security.bootstrap_path.as_ref().unwrap()).unwrap();
    let issuer = state.active_ca(CaRole::Node).unwrap();
    let ca_key = rustls::pki_types::PrivateKeyDer::try_from(
        crypto::unwrap_key(
            &master,
            issuer.private_key_wrapped.as_ref().unwrap(),
            "reliaburger-node-ca-wrap-v1",
        )
        .unwrap(),
    )
    .unwrap();
    let ca_key =
        rcgen::KeyPair::from_der_and_sign_algo(&ca_key, &rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let issuer_params = ca::issuer_params_from_der(&issuer.certificate_der).unwrap();
    let issuer = rcgen::Issuer::from_params(&issuer_params, &ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.serial_number = Some(identity.serial.0.into());
    params.subject_alt_names = vec![rcgen::SanType::URI(
        ca::node_spiffe_uri("node-01").try_into().unwrap(),
    )];
    params.extended_key_usages = vec![
        rcgen::ExtendedKeyUsagePurpose::ServerAuth,
        rcgen::ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::seconds(300);
    params.not_after = now + time::Duration::seconds(120);
    identity.certificate_der = params.signed_by(&key, &issuer).unwrap().der().to_vec();
    identity.private_key_der = key.serialize_der();
    identity_store::save(&identity_dir, &identity).unwrap();
    let (mut bun, address) = spawn_bun_with_port_retry(true, || {
        let [gossip, raft, reporting] = reserve_ports();
        node.cluster.gossip_port = gossip;
        node.cluster.raft_port = raft;
        node.cluster.reporting_port = reporting;
        std::fs::write(&node_path, toml::to_string_pretty(&node).unwrap()).unwrap();
        (
            node_path.clone(),
            reserve_address(),
            root.path().join("renewal-bun.log"),
        )
    });
    let deadline = Instant::now() + WAIT;
    let renewed = loop {
        bun.assert_running();
        let current = identity_store::load(&identity_dir).unwrap().unwrap();
        if current.serial.0 > original_serial.0 {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "Bun did not renew its due node certificate: {}",
            std::fs::read_to_string(&bun.log_path).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(renewed.not_after > std::time::SystemTime::now() + Duration::from_secs(24 * 3600));
    let endpoint = format!("https://{address}");
    let ca = cluster_dir.join("identity/root-ca.crt");
    wait_for_relish(
        &mut bun,
        &[
            "--endpoint",
            &endpoint,
            "--ca-cert",
            ca.to_str().unwrap(),
            "status",
        ],
    );
    drop(bun);
    let mut restarted = BunProcess::spawn(
        &node_path,
        address,
        true,
        root.path().join("renewal-restart.log"),
    );
    wait_for_relish(
        &mut restarted,
        &[
            "--endpoint",
            &endpoint,
            "--ca-cert",
            ca.to_str().unwrap(),
            "status",
        ],
    );
    let after_restart = identity_store::load(&identity_dir).unwrap().unwrap();
    assert_eq!(after_restart.certificate_der, renewed.certificate_der);
}

/// A node identity named `node_id`, its leaf signed by `issuer`, trusting
/// `trust`. `generation` is the issuer's Node CA generation.
fn rotation_identity(
    hierarchy: &ca::CaHierarchy,
    issuer: &ca::GeneratedCa,
    generation: u64,
    node_id: &str,
    serial: u64,
    trust: reliaburger::sesame::trust::TrustSet,
) -> reliaburger::sesame::identity_store::NodeIdentity {
    let (certificate_der, private_key_der, _) = ca::issue_node_cert(
        node_id,
        SerialNumber(serial),
        &issuer.signing_keypair,
        &issuer.certificate_params,
    )
    .unwrap();
    reliaburger::sesame::identity_store::NodeIdentity {
        node_id: node_id.into(),
        certificate_der,
        private_key_der,
        serial: SerialNumber(serial),
        ca_generation: generation,
        trust,
        node_ca_der: issuer.ca.certificate_der.clone(),
        root_ca_der: hierarchy.root.ca.certificate_der.clone(),
        not_before: SystemTime::UNIX_EPOCH,
        not_after: SystemTime::UNIX_EPOCH,
    }
}

/// A leader serving Bun's real API router over mTLS and a follower, both on
/// the original Node CA, with a council that can rotate it (#2713).
struct RotationFixture {
    hierarchy: ca::CaHierarchy,
    council: Arc<CouncilNode>,
    leader: reliaburger::sesame::credentials::LiveNodeIdentity,
    follower: reliaburger::sesame::credentials::LiveNodeIdentity,
    /// The follower's placement route on the leader's API.
    url: String,
    successor: Option<ca::GeneratedCa>,
    _directories: [tempfile::TempDir; 2],
    _stop: tokio_util::sync::DropGuard,
}

impl RotationFixture {
    async fn start() -> Self {
        use reliaburger::sesame::{
            connection::{ConnectionTimeouts, serve_router_over_tls},
            credentials::LiveNodeIdentity,
            identity_store, mtls,
            trust::TrustSet,
        };
        let hierarchy = ca::generate_ca_hierarchy("finalise", &IKM).unwrap();
        let council = council(&hierarchy, true).await;
        let old_trust = TrustSet::single(
            hierarchy.node.ca.certificate_der.clone(),
            hierarchy.root.ca.certificate_der.clone(),
        );
        let load = |identity| {
            let directory = tempfile::tempdir().unwrap();
            identity_store::save(directory.path(), &identity).unwrap();
            let live = LiveNodeIdentity::load(directory.path()).unwrap();
            (live, directory)
        };
        let (leader, leader_directory) = load(rotation_identity(
            &hierarchy,
            &hierarchy.node,
            0,
            "leader",
            20,
            old_trust.clone(),
        ));
        let (follower, follower_directory) = load(rotation_identity(
            &hierarchy,
            &hierarchy.node,
            0,
            "node",
            21,
            old_trust,
        ));

        // The leader's API as Bun serves it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = tokio_util::sync::CancellationToken::new();
        tokio::spawn(serve_router_over_tls(
            listener,
            tokio_rustls::TlsAcceptor::from(
                mtls::build_live_api_server_config(&leader, mtls::CrlHandle::default()).unwrap(),
            ),
            router(council.clone(), None),
            ConnectionTimeouts::PRODUCTION,
            shutdown.clone(),
        ));
        Self {
            hierarchy,
            council,
            leader,
            follower,
            url: format!("https://{address}/v1/placements/node"),
            successor: None,
            _directories: [leader_directory, follower_directory],
            _stop: shutdown.drop_guard(),
        }
    }

    /// Begin a Node CA rotation, and move both nodes onto the new CA: each
    /// installs the two-CA trust set and renews its leaf.
    async fn renew_both(&mut self) {
        use reliaburger::sesame::trust::TrustSet;
        let successor = ca::generate_intermediate_ca(
            CaRole::Node,
            "finalise",
            SerialNumber(50),
            self.hierarchy.root.ca.serial,
            &self.hierarchy.root.signing_keypair,
            &self.hierarchy.root.certificate_params,
            &IKM,
        )
        .unwrap();
        self.council
            .write(RaftRequest::CaRotationBegin {
                role: CaRole::Node,
                ca: Box::new(reliaburger::sesame::types::CertificateAuthority {
                    generation: 1,
                    ..successor.ca.clone()
                }),
            })
            .await
            .unwrap();
        let both = TrustSet::from_state(&*self.council.security_state().await).unwrap();
        assert_eq!(both.node_cas.len(), 2);
        for (live, name, serial) in [(&self.leader, "leader", 30), (&self.follower, "node", 31)] {
            live.adopt_trust(&both).await.unwrap();
            live.replace(
                rotation_identity(&self.hierarchy, &successor, 1, name, serial, both.clone()),
                &both,
            )
            .await
            .unwrap();
        }
        self.successor = Some(successor);
    }

    /// Finalise the rotation: only the new CA is trusted, by the council and
    /// by both nodes.
    async fn finalise(&self) {
        use reliaburger::sesame::trust::TrustSet;
        let now_unix_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let finalised = self
            .council
            .write(RaftRequest::CaRotationFinalize {
                role: CaRole::Node,
                now_unix_ms,
            })
            .await
            .unwrap();
        assert!(
            !matches!(
                finalised,
                reliaburger::council::CouncilResponse::Refused { .. }
            ),
            "{finalised:?}"
        );
        let new_only = TrustSet::from_state(&*self.council.security_state().await).unwrap();
        assert_eq!(
            new_only.node_cas,
            vec![self.successor.as_ref().unwrap().ca.certificate_der.clone()]
        );
        for live in [&self.leader, &self.follower] {
            live.adopt_trust(&new_only).await.unwrap();
        }
    }
}

/// #2713: a node renews onto the new Node CA, but the connection its client
/// pooled before that still carries its old leaf. Once finalise retires the
/// old CA, the leader must close that connection rather than refuse every
/// request on it, so the node's next poll handshakes again with its new
/// leaf. Before the fix every placement poll on the pooled connection
/// answered 403 until the connection happened to close, the node's view
/// lease lapsed after 60 seconds, and cross-node routing fell back to local
/// backends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_pooled_before_a_renewal_is_replaced_once_its_node_ca_is_retired() {
    use reliaburger::sesame::mtls;
    let mut fixture = RotationFixture::start().await;
    // The follower's cluster client, pooling connections as Bun's did.
    let client = mtls::build_live_cluster_http_client(
        &fixture.follower,
        mtls::CrlHandle::default(),
        Some("internal-token"),
    )
    .unwrap();
    let url = fixture.url.clone();
    let poll = || async { client.get(&url).send().await.unwrap().status() };
    assert_eq!(poll().await, StatusCode::OK);

    // Begin: both CAs are trusted, and both nodes renew onto the new one.
    fixture.renew_both().await;
    // The pooled connection still carries the follower's old leaf, which
    // both CAs being trusted still admits.
    assert_eq!(poll().await, StatusCode::OK);

    // Finalise: only the new CA is trusted.
    fixture.finalise().await;

    // The first poll may still land on the stale connection; it's refused,
    // and the connection closes. Every poll after it handshakes with the
    // new leaf.
    let first = poll().await;
    assert!(
        first == StatusCode::OK || first == StatusCode::FORBIDDEN,
        "the stale connection answered {first}"
    );
    for _ in 0..3 {
        assert_eq!(poll().await, StatusCode::OK);
    }
    fixture.council.shutdown().await.unwrap();
}

/// Six requests at once, as the soak's job checker sends through a
/// follower, which forwards each to the leader.
const CONCURRENT_REQUESTS: usize = 6;

/// Send [`CONCURRENT_REQUESTS`] placement polls through `http` at once, so
/// its pool opens (or reuses) that many connections, and return their
/// statuses.
async fn poll_concurrently(http: &reliaburger::cluster::ClusterHttp, url: &str) -> Vec<StatusCode> {
    futures_util::future::join_all(
        (0..CONCURRENT_REQUESTS).map(|_| async { http.get(url).send().await.unwrap().status() }),
    )
    .await
}

/// #2713, the rehearsal of 7 December: a follower that relays requests to
/// the leader pools one connection per request in flight. The leader closes
/// a stale connection after refusing one request on it, but each of the
/// others still carries the follower's pre-renewal leaf, so the first round
/// after finalise was refused on every one of them, and the follower relayed
/// each 403 to its caller. Bun's cluster client starts a new pool when its
/// leaf is renewed, so nothing is refused after finalise.
///
/// The same rotation against a client built once, as Bun's was, shows the
/// setup does leave stale connections behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_request_is_refused_after_finalise_when_the_pool_outlived_a_renewal() {
    use reliaburger::{cluster::ClusterHttp, sesame::mtls};
    let mut fixture = RotationFixture::start().await;
    let bearer = Some("internal-token".to_string());
    let live = ClusterHttp::live(fixture.follower.clone(), mtls::CrlHandle::default())
        .unwrap()
        .with_bearer(bearer.clone());
    let built_once = ClusterHttp::secure(
        mtls::build_live_cluster_http_client(&fixture.follower, mtls::CrlHandle::default(), None)
            .unwrap(),
    )
    .with_bearer(bearer);
    for http in [&live, &built_once] {
        assert_eq!(
            poll_concurrently(http, &fixture.url).await,
            vec![StatusCode::OK; CONCURRENT_REQUESTS]
        );
    }

    fixture.renew_both().await;
    // Both CAs are trusted: every connection is admitted, old leaf or new.
    for http in [&live, &built_once] {
        assert_eq!(
            poll_concurrently(http, &fixture.url).await,
            vec![StatusCode::OK; CONCURRENT_REQUESTS]
        );
    }

    fixture.finalise().await;
    assert_eq!(
        poll_concurrently(&live, &fixture.url).await,
        vec![StatusCode::OK; CONCURRENT_REQUESTS],
        "the live client sent a request with the retired leaf"
    );
    let stale = poll_concurrently(&built_once, &fixture.url).await;
    assert!(
        stale.contains(&StatusCode::FORBIDDEN),
        "the client built once kept no stale connection, so this test shows nothing: {stale:?}"
    );
    fixture.council.shutdown().await.unwrap();
}

/// Send [`CONCURRENT_REQUESTS`] placement polls at once through the client
/// `http` hands out now, with no bearer of its own: the client's default
/// `Authorization` header has to carry the service token, as the registry
/// client's does.
async fn poll_with_default_bearer(
    http: &reliaburger::cluster::ClusterHttp,
    url: &str,
) -> Vec<StatusCode> {
    let client = http.client();
    futures_util::future::join_all(
        (0..CONCURRENT_REQUESTS).map(|_| async { client.get(url).send().await.unwrap().status() }),
    )
    .await
}

/// #2770: Bun's registry client, which the Pickle P2P pulls, the replica
/// copies and the heal loop share, was built once with the service token as
/// a default header, so its pool outlived every renewal and kept presenting
/// the retired leaf after finalise. Built from the live identity, it starts
/// a new pool when the leaf is renewed, and the new client still carries
/// the token.
///
/// The placement route refuses a connection with a retired leaf (#2719) and
/// a request without the token, so it shows both. The Pickle router checks
/// neither the leaf's CA after the handshake nor anything but the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_registry_client_drops_its_pool_when_the_node_renews() {
    use reliaburger::{cluster::ClusterHttp, sesame::mtls};
    let mut fixture = RotationFixture::start().await;
    let token = Some("internal-token");
    let registry = ClusterHttp::live_with_default_bearer(
        fixture.follower.clone(),
        mtls::CrlHandle::default(),
        token,
    )
    .unwrap();
    // How Bun built it before: one client for the life of the node.
    let built_once = ClusterHttp::secure(
        mtls::build_live_cluster_http_client(&fixture.follower, mtls::CrlHandle::default(), token)
            .unwrap(),
    );
    for http in [&registry, &built_once] {
        assert_eq!(
            poll_with_default_bearer(http, &fixture.url).await,
            vec![StatusCode::OK; CONCURRENT_REQUESTS]
        );
    }

    fixture.renew_both().await;
    for http in [&registry, &built_once] {
        assert_eq!(
            poll_with_default_bearer(http, &fixture.url).await,
            vec![StatusCode::OK; CONCURRENT_REQUESTS]
        );
    }

    fixture.finalise().await;
    assert_eq!(
        poll_with_default_bearer(&registry, &fixture.url).await,
        vec![StatusCode::OK; CONCURRENT_REQUESTS],
        "the registry client sent a request with the retired leaf, or without its token"
    );
    let stale = poll_with_default_bearer(&built_once, &fixture.url).await;
    assert!(
        stale.contains(&StatusCode::FORBIDDEN),
        "the client built once kept no stale connection, so this test shows nothing: {stale:?}"
    );
    fixture.council.shutdown().await.unwrap();
}

/// #2720: the council allocates a renewal's serial before the node installs
/// the leaf. When the response is lost (or the node crashes in between), the
/// node still holds only its old-CA leaf, so finalise must wait until the
/// node proves it holds a new one, by authenticating with it.
#[tokio::test]
async fn a_lost_renewal_response_holds_finalise_until_the_node_presents_its_new_leaf() {
    let hierarchy = ca::generate_ca_hierarchy("lost-renewal", &IKM).unwrap();
    let council = council(&hierarchy, true).await;
    // The node joined under the first Node CA.
    council
        .write(RaftRequest::AllocateNodeSerial {
            node_id: "node".into(),
        })
        .await
        .unwrap();
    let old_leaf = peer(&hierarchy, 100);

    let successor = ca::generate_intermediate_ca(
        CaRole::Node,
        "lost-renewal",
        SerialNumber(50),
        hierarchy.root.ca.serial,
        &hierarchy.root.signing_keypair,
        &hierarchy.root.certificate_params,
        &IKM,
    )
    .unwrap();
    council
        .write(RaftRequest::CaRotationBegin {
            role: CaRole::Node,
            ca: Box::new(reliaburger::sesame::types::CertificateAuthority {
                generation: 1,
                ..successor.ca.clone()
            }),
        })
        .await
        .unwrap();
    let acknowledgement = |state: &SecurityState| renewal::TrustAcknowledgement {
        compatibility: reliaburger::compatibility::CURRENT,
        node_ca_fingerprints: state
            .trusted_cas(CaRole::Node)
            .iter()
            .map(|ca| reliaburger::sesame::identity_store::root_ca_fingerprint(&ca.certificate_der))
            .collect(),
    };
    let state = council.security_state().await.clone();
    renewal::acknowledge_trust(&council, &old_leaf, &acknowledgement(&state))
        .await
        .unwrap();

    // The node renews; the council allocates and signs, but the response
    // never reaches the node, which keeps its old leaf.
    let (lost, _) = request("node");
    renewal::issue_renewal(&council, &old_leaf, &lost, ca::NODE_LEAF_LIFETIME, None)
        .await
        .unwrap();
    let finalise = || async {
        let now_unix_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        council
            .write(RaftRequest::CaRotationFinalize {
                role: CaRole::Node,
                now_unix_ms,
            })
            .await
            .unwrap()
    };
    let early = finalise().await;
    assert!(
        matches!(
            &early,
            reliaburger::council::CouncilResponse::Refused { reason } if reason.contains("node")
        ),
        "finalise passed while the node holds only its old-CA leaf: {early:?}"
    );

    // The node is still due to renew, so it does, and this time installs the
    // leaf. Its next acknowledgement authenticates with the new leaf, which
    // proves it holds one.
    let (retry, _) = request("node");
    renewal::issue_renewal(&council, &old_leaf, &retry, ca::NODE_LEAF_LIFETIME, None)
        .await
        .unwrap();
    let (new_leaf, _, _) = ca::issue_node_cert(
        "node",
        SerialNumber(102),
        &successor.signing_keypair,
        &successor.certificate_params,
    )
    .unwrap();
    let new_leaf = TlsPeerCertificate(new_leaf.into());
    let state = council.security_state().await.clone();
    renewal::acknowledge_trust(&council, &new_leaf, &acknowledgement(&state))
        .await
        .unwrap();
    let done = finalise().await;
    assert!(
        !matches!(done, reliaburger::council::CouncilResponse::Refused { .. }),
        "{done:?}"
    );
    council.shutdown().await.unwrap();
}
