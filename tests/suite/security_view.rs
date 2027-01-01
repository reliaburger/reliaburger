//! A node with no Raft seat gets its security state from the leader (#1477).
//!
//! Without it, an mTLS node past the council cap never received API tokens,
//! so its listener stayed closed and Bun restarted every 30 s, and a
//! revocation or a rotated CA never reached it.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use reliaburger::{
    council::{
        CouncilConfig, CouncilNode, CouncilNodeInfo, RaftRequest,
        log_store::MemLogStore,
        network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter},
        state_machine::CouncilStateMachine,
    },
    sesame::{
        ca,
        renewal::TlsPeerCertificate,
        security_view::SecurityView,
        types::{ApiRole, ApiToken, CrlEntry, SecurityState, SerialNumber, TokenScope},
    },
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tower::ServiceExt;

const IKM: [u8; 32] = [42; 32];

async fn council(hierarchy: &ca::CaHierarchy, lead: bool) -> Arc<CouncilNode> {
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
    if lead {
        node.initialize(BTreeMap::from([(
            1,
            CouncilNodeInfo::new("127.0.0.1:9000".parse().unwrap(), "leader"),
        )]))
        .await
        .unwrap();
        crate::cluster_support::wait_until_leading(&node).await;
        node.write(RaftRequest::SecurityStateInit(Box::new(SecurityState {
            certificate_authorities: vec![
                hierarchy.root.ca.clone(),
                hierarchy.node.ca.clone(),
                hierarchy.ingress.ca.clone(),
            ],
            api_tokens: vec![token("ops"), token("ci")],
            next_serial: 100,
            ..Default::default()
        })))
        .await
        .unwrap();
    }
    node
}

fn token(name: &str) -> ApiToken {
    ApiToken {
        fault_grant: None,
        name: name.into(),
        token_hash: name.as_bytes().to_vec(),
        role: ApiRole::Admin,
        kind: reliaburger::sesame::types::TokenKind::Human,
        scope: TokenScope::default(),
        expires_at: None,
        created_at: std::time::SystemTime::now(),
        previous_secret: None,
    }
}

fn names(tokens: &[ApiToken]) -> Vec<&str> {
    tokens.iter().map(|token| token.name.as_str()).collect()
}

/// The certificate a node past the cap presents: a current leaf for
/// `node-8`, signed by the Node CA.
fn peer(hierarchy: &ca::CaHierarchy, serial: u64) -> TlsPeerCertificate {
    let (leaf, _, _) = ca::issue_node_cert(
        "node-8",
        SerialNumber(serial),
        &hierarchy.node.signing_keypair,
        &hierarchy.node.certificate_params,
    )
    .unwrap();
    TlsPeerCertificate(leaf.into())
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

async fn get_view(router: Router, token: Option<&str>) -> (StatusCode, Option<SecurityView>) {
    get_view_at(router, token, "").await
}

async fn get_view_at(
    router: Router,
    token: Option<&str>,
    query: &str,
) -> (StatusCode, Option<SecurityView>) {
    let mut request = Request::get(format!("/v1/cluster/security-view{query}"));
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = router
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).ok())
}

#[tokio::test]
async fn the_leader_serves_a_node_its_view_and_nothing_that_issues_identity() {
    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let leader = council(&hierarchy, true).await;

    let (status, view) = get_view(
        router(Arc::clone(&leader), Some(peer(&hierarchy, 10))),
        Some("internal-token"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let view = view.unwrap().security;
    assert_eq!(names(&view.api_tokens), ["ops", "ci"]);
    for ca in &view.certificate_authorities {
        assert_eq!(
            ca.private_key_wrapped.is_some(),
            ca.role == reliaburger::sesame::types::CaRole::Ingress,
            "{:?}",
            ca.role
        );
    }
    assert_eq!(view.next_serial, 0);
    leader.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_view_needs_a_current_node_certificate_and_the_service_token() {
    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let leader = council(&hierarchy, true).await;

    let (status, _) = get_view(router(Arc::clone(&leader), None), Some("internal-token")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no node certificate");

    let (status, _) = get_view(
        router(Arc::clone(&leader), Some(peer(&hierarchy, 10))),
        None,
    )
    .await;
    assert_ne!(status, StatusCode::OK, "no service token");

    let other = ca::generate_ca_hierarchy("other", &IKM).unwrap();
    let (status, _) = get_view(
        router(Arc::clone(&leader), Some(peer(&other, 10))),
        Some("internal-token"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a leaf from another cluster");

    leader
        .write(RaftRequest::RevokeCertificate(CrlEntry {
            serial: SerialNumber(11),
            issuer: reliaburger::sesame::types::CaRole::Node,
            revoked_at: std::time::SystemTime::now(),
            reason: "test".into(),
            expires_at: None,
        }))
        .await
        .unwrap();
    let (status, _) = get_view(
        router(Arc::clone(&leader), Some(peer(&hierarchy, 11))),
        Some("internal-token"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a revoked leaf");
    leader.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_node_without_a_seat_refuses_to_serve_a_view() {
    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let outsider = council(&hierarchy, false).await;
    let (status, _) = get_view(
        router(Arc::clone(&outsider), Some(peer(&hierarchy, 10))),
        Some("internal-token"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    outsider.shutdown().await.unwrap();
}

/// What the node does with the view: its council handle serves it to
/// every reader while its own replica holds nothing, and the next view
/// replaces it, so a token revoked on the leader stops working there too.
#[tokio::test]
async fn a_node_without_a_seat_reads_the_leaders_view_and_follows_revocations() {
    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let leader = council(&hierarchy, true).await;
    let outsider = council(&hierarchy, false).await;
    assert!(!outsider.holds_security_state().await);
    assert!(outsider.api_tokens().await.is_empty());

    let view = || async {
        get_view(
            router(Arc::clone(&leader), Some(peer(&hierarchy, 10))),
            Some("internal-token"),
        )
        .await
        .1
        .unwrap()
    };
    outsider.adopt_leader_security_view(view().await).await;
    assert_eq!(names(&outsider.api_tokens().await), ["ops", "ci"]);
    assert_eq!(
        outsider
            .security_state()
            .await
            .certificate_authorities
            .len(),
        3
    );

    leader
        .write(RaftRequest::RevokeApiToken {
            name: "ci".into(),
            now_unix_ms: 0,
        })
        .await
        .unwrap();
    outsider.adopt_leader_security_view(view().await).await;
    assert_eq!(names(&outsider.api_tokens().await), ["ops"]);

    // A node whose replica holds the state reads its own, whatever it was given.
    leader
        .adopt_leader_security_view(SecurityView {
            compatibility: reliaburger::compatibility::CURRENT,
            security: SecurityState::default(),
            permissions: BTreeMap::new(),
            acme: None,
        })
        .await;
    assert!(leader.holds_security_state().await);
    assert_eq!(
        leader.security_state().await.certificate_authorities.len(),
        3
    );
    leader.shutdown().await.unwrap();
    outsider.shutdown().await.unwrap();
}

/// A leader, and a member (`node-8`) that holds its state. Both tokens work
/// on the member, so a test that revokes one later starts from a token that
/// worked there.
async fn leader_and_member(
    hierarchy: &ca::CaHierarchy,
    tokens: Vec<ApiToken>,
) -> (InMemoryRaftRouter, Arc<CouncilNode>, Arc<CouncilNode>) {
    let network = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    for id in 1..=2u64 {
        let node = Arc::new(
            CouncilNode::new(
                id,
                CouncilConfig {
                    heartbeat_interval_ms: 50,
                    election_timeout_min_ms: 150,
                    election_timeout_max_ms: 300,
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
        nodes.push(node);
    }
    let (leader, former) = (Arc::clone(&nodes[0]), Arc::clone(&nodes[1]));
    leader
        .initialize(BTreeMap::from([(
            1,
            CouncilNodeInfo::new("127.0.0.1:9000".parse().unwrap(), "leader"),
        )]))
        .await
        .unwrap();
    crate::cluster_support::wait_until_leading(&leader).await;
    leader
        .write(RaftRequest::SecurityStateInit(Box::new(SecurityState {
            certificate_authorities: vec![
                hierarchy.root.ca.clone(),
                hierarchy.node.ca.clone(),
                hierarchy.ingress.ca.clone(),
            ],
            api_tokens: tokens,
            next_serial: 100,
            ..Default::default()
        })))
        .await
        .unwrap();
    leader
        .add_learner(
            2,
            CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "node-8"),
        )
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while names(&former.api_tokens().await) != ["ops", "ci"] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the member never caught up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (network, leader, former)
}

/// Whether the council's membership, as `node` knows it, names node 2.
fn lists_node_2(node: &CouncilNode) -> bool {
    let metrics = node.metrics().borrow().clone();
    metrics
        .membership_config
        .membership()
        .get_node(&2)
        .is_some()
}

/// Cut the member off, take its seat away while it can't hear about it, and
/// connect it again. Checks that it really was evicted: the leader no longer
/// lists it, and the member, which missed that, still lists itself.
async fn evict_while_away(
    network: &InMemoryRaftRouter,
    leader: &CouncilNode,
    former: &CouncilNode,
    meanwhile: Vec<RaftRequest>,
) {
    assert!(lists_node_2(leader), "setup: node 2 was never a member");
    network.partition(1, 2).await;
    leader.remove_learner(2).await.unwrap();
    for request in meanwhile {
        leader.write(request).await.unwrap();
    }
    network.heal().await;
    // Long enough for several heartbeats, had the leader still sent any.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!lists_node_2(leader), "setup: node 2 was not evicted");
    assert!(
        lists_node_2(former),
        "setup: node 2 heard about its own removal"
    );
}

/// A node that lost its seat keeps the copy of the state it had, on disk.
/// It must follow the leader's view from then on, or a token revoked after it
/// left works there until it gets a seat again. It was away when the leader
/// removed it, so its own membership still lists it: asking itself whether
/// it's a member gives the wrong answer (#3498).
#[tokio::test]
async fn a_node_that_lost_its_seat_follows_later_revocations() {
    use reliaburger::sesame::token::{create_token, find_valid_token};

    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let ci = create_token("ci", ApiRole::Admin, TokenScope::default(), None).unwrap();
    let (network, leader, former) =
        leader_and_member(&hierarchy, vec![token("ops"), ci.token.clone()]).await;
    assert!(
        find_valid_token(&ci.plaintext, &former.api_tokens().await).is_ok(),
        "setup: the token didn't work on the member before it was revoked"
    );
    evict_while_away(
        &network,
        &leader,
        &former,
        vec![RaftRequest::RevokeApiToken {
            name: "ci".into(),
            now_unix_ms: 0,
        }],
    )
    .await;
    assert_eq!(
        names(&leader.api_tokens().await),
        ["ops"],
        "setup: the leader didn't revoke the token"
    );

    // It does what the security refresh does on every tick.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (_, view) = get_view(
            router(Arc::clone(&leader), Some(peer(&hierarchy, 10))),
            Some("internal-token"),
        )
        .await;
        let view = view.expect("setup: the leader serves its view");
        assert_eq!(names(&view.security.api_tokens), ["ops"]);
        former.adopt_leader_security_view(view).await;
        let tokens = former.api_tokens().await;
        if find_valid_token(&ci.plaintext, &tokens).is_err() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "a revoked token still works on a node that lost its seat; it holds {:?}",
            names(&tokens)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    leader.shutdown().await.unwrap();
    former.shutdown().await.unwrap();
}

/// The same node's `[appliance]` settings: it must ask the leader, or say it
/// can't, and never answer with the setting it had when it left. No leader
/// address is known to this router, so the right answer here is a refusal
/// (#3498).
#[tokio::test]
async fn a_node_that_lost_its_seat_does_not_serve_old_appliance_settings() {
    use reliaburger::appliance::settings::ApplianceSettings;

    async fn settings(council: &Arc<CouncilNode>) -> (StatusCode, String) {
        let response = router(Arc::clone(council), None)
            .oneshot(
                Request::get("/v1/os/settings")
                    .header("authorization", "Bearer internal-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }
    fn set(console_chaos: bool) -> Vec<RaftRequest> {
        ApplianceSettings { console_chaos }
            .council_entries()
            .into_iter()
            .map(|(key, value)| RaftRequest::ConfigSet { key, value })
            .collect()
    }

    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let (network, leader, former) =
        leader_and_member(&hierarchy, vec![token("ops"), token("ci")]).await;
    for request in set(true) {
        leader.write(request).await.unwrap();
    }
    let on = serde_json::to_string(&ApplianceSettings {
        console_chaos: true,
    })
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while settings(&former).await != (StatusCode::OK, on.clone()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "setup: the member never served the setting: {:?}",
            settings(&former).await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    evict_while_away(&network, &leader, &former, set(false)).await;
    let (status, body) = settings(&leader).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(body, on, "setup: the leader didn't change the setting");

    let answer = settings(&former).await;
    assert_ne!(
        answer,
        (StatusCode::OK, on),
        "a node that lost its seat still serves the setting it had when it left"
    );
    leader.shutdown().await.unwrap();
    former.shutdown().await.unwrap();
}

/// #2538: a node with no Raft seat enforces a token's `[permission]` block as
/// a voter does. Its replica holds no permissions, so the block has to come
/// with the leader's view; without it, a token narrowed to `ns-a` deployed
/// and pushed to any namespace through that node.
#[tokio::test]
async fn a_node_without_a_seat_enforces_the_leaders_permission_blocks() {
    use reliaburger::pickle::{
        api::PickleState,
        registry_auth::{DEFAULT_UPLOAD_TTL, QuotaConfig, UploadSessions},
        store::{BlobStore, compute_sha256},
        types::ManifestCatalog,
    };
    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let leader = council(&hierarchy, true).await;
    let created = reliaburger::sesame::token::create_token(
        "ci-a",
        ApiRole::Deployer,
        TokenScope::default(),
        None,
    )
    .unwrap();
    leader
        .write(RaftRequest::CreateApiToken(created.token.clone()))
        .await
        .unwrap();
    leader
        .write(RaftRequest::PermissionSpec {
            name: "ci-a".into(),
            spec: Box::new(reliaburger::config::PermissionSpec {
                actions: vec!["deploy".into()],
                apps: vec!["*".into()],
                namespaces: Some(vec!["ns-a".into()]),
            }),
        })
        .await
        .unwrap();

    let outsider = council(&hierarchy, false).await;
    let (status, view) = get_view(
        router(Arc::clone(&leader), Some(peer(&hierarchy, 10))),
        Some("internal-token"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    outsider.adopt_leader_security_view(view.unwrap()).await;
    assert!(!outsider.holds_security_state().await);
    // Bun's token refresh fills the store the API and the registry share.
    let tokens = reliaburger::sesame::auth::new_token_store();
    *tokens.write().await = outsider.api_tokens().await;

    // The API: a deploy into `ns-b` is refused by the block.
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let api = reliaburger::bun::api::router(
        tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&outsider)),
        Some(tokens.clone()),
        Some("internal-token".into()),
        None,
        None,
        None,
        0,
        None,
    );
    let response = api
        .oneshot(
            Request::post("/v1/apply")
                .header("authorization", format!("Bearer {}", created.plaintext))
                .body(Body::from(
                    "[app.web]\nimage = \"busybox:1.36\"\nnamespace = \"ns-b\"\n",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("does not grant deploy"), "{body}");

    // The registry: a push to `ns-b/app` is refused; one to `ns-a/app` gets
    // past the block (it fails later, with no leader to commit to).
    let root = tempfile::tempdir().unwrap();
    let store = Arc::new(BlobStore::new(root.path().join("blobs")));
    let config = compute_sha256(b"config");
    store.write_blob(b"config", &config).unwrap();
    let manifest = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"digest": config.as_str(), "size": 6}, "layers": []
    }))
    .unwrap();
    let registry = reliaburger::pickle::api::router(PickleState {
        store,
        catalog: Arc::new(tokio::sync::RwLock::new(ManifestCatalog::default())),
        node_raft_id: 8,
        council: Some(Arc::clone(&outsider)),
        forwarder: None,
        test_leases: Default::default(),
        repository_writers: Default::default(),
        persist_path: None,
        auth: Some(reliaburger::sesame::auth::AuthState::new(tokens, None)),
        require_read_auth: false,
        allow_unauthenticated_bootstrap: false,
        quota: QuotaConfig::default(),
        sessions: UploadSessions::new(DEFAULT_UPLOAD_TTL),
    });
    let push = |repository: &str| {
        Request::put(format!("/v2/{repository}/manifests/v1"))
            .header("authorization", format!("Bearer {}", created.plaintext))
            .header("content-type", "application/vnd.oci.image.manifest.v1+json")
            .body(Body::from(manifest.clone()))
            .unwrap()
    };
    let refused = registry.clone().oneshot(push("ns-b/app")).await.unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let granted = tokio::time::timeout(
        Duration::from_secs(30),
        registry.clone().oneshot(push("ns-a/app")),
    )
    .await
    .unwrap()
    .unwrap();
    assert_ne!(granted.status(), StatusCode::FORBIDDEN);
    assert_ne!(granted.status(), StatusCode::UNAUTHORIZED);

    leader.shutdown().await.unwrap();
    outsider.shutdown().await.unwrap();
}

/// #2751: a node with no Raft seat answers ACME challenges and serves ACME
/// certificates from the leader's view, as a voter does from its replica.
/// The view carries the challenges, the settings and the certificates with
/// their sealed keys, never the account, and adopting it wakes the node's
/// ingress through the same feed a voter's apply does.
#[tokio::test]
async fn a_node_without_a_seat_follows_the_leaders_acme_state() {
    use reliaburger::wrapper::acme::state::AcmeChallenge;
    use reliaburger::wrapper::acme::{AcmeChange, AcmeSettings};

    const TOKEN: &str = "evaGxfADs6pSRb2LAv9IZf17Dt3juxGJ-PCt92wr-oA";
    let hierarchy = ca::generate_ca_hierarchy("view", &IKM).unwrap();
    let leader = council(&hierarchy, true).await;
    let outsider = council(&hierarchy, false).await;
    let settings = AcmeSettings {
        directory: "https://127.0.0.1:14000/dir".to_string(),
        contact: "ops@example.com".to_string(),
        directory_roots_pem: None,
    };
    for change in [
        AcmeChange::Settings {
            settings: settings.clone(),
            seed: true,
        },
        AcmeChange::Account(reliaburger::wrapper::acme::state::AcmeAccount {
            directory: settings.directory.clone(),
            account_url: "https://127.0.0.1:14000/my-account/1".to_string(),
            sealed_credentials: reliaburger::sesame::crypto::wrap_key(
                &IKM,
                b"{}",
                reliaburger::wrapper::acme::state::ACCOUNT_WRAP_INFO,
            )
            .unwrap(),
            created_at_unix: 0,
            contact: "ops@example.com".to_string(),
        }),
        AcmeChange::AddChallenge {
            token: TOKEN.to_string(),
            challenge: AcmeChallenge {
                host: "shop.example.com".to_string(),
                key_authorization: format!("{TOKEN}.thumbprint"),
                expires_at_unix: i64::MAX,
            },
        },
    ] {
        leader
            .write(RaftRequest::Acme(Box::new(change)))
            .await
            .unwrap();
    }
    let mut updates = outsider.acme_updates();
    assert!(updates.borrow_and_update().challenges.is_empty());

    let (status, view) = get_view(
        router(Arc::clone(&leader), Some(peer(&hierarchy, 10))),
        Some("internal-token"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let view = view.unwrap();
    let acme = view.acme.as_ref().unwrap();
    assert!(acme.account.is_none(), "the account stays with the council");
    assert_eq!(acme.settings, Some(settings));
    let generation = acme.generation;
    outsider.adopt_leader_security_view(view).await;

    assert!(updates.has_changed().unwrap());
    let path = format!("/.well-known/acme-challenge/{TOKEN}");
    assert_eq!(
        updates
            .borrow_and_update()
            .challenge_answer("shop.example.com", &path, 0),
        Some(format!("{TOKEN}.thumbprint").as_str())
    );

    // Review M7: a node that holds this generation gets no ACME state again,
    // and keeps what it has.
    let (_, unchanged) = get_view_at(
        router(Arc::clone(&leader), Some(peer(&hierarchy, 10))),
        Some("internal-token"),
        &format!("?acme_generation={generation}"),
    )
    .await;
    let unchanged = unchanged.unwrap();
    assert!(unchanged.acme.is_none());
    outsider.adopt_leader_security_view(unchanged).await;
    assert!(!updates.has_changed().unwrap());
    assert!(!updates.borrow().challenges.is_empty());

    // A node whose replica holds the state ignores a view's ACME state, as
    // it does the rest of the view.
    let mut own = leader.acme_updates();
    own.borrow_and_update();
    leader
        .adopt_leader_security_view(SecurityView {
            compatibility: reliaburger::compatibility::CURRENT,
            security: SecurityState::default(),
            permissions: BTreeMap::new(),
            acme: None,
        })
        .await;
    assert!(!own.has_changed().unwrap());
    assert!(!own.borrow().challenges.is_empty());
    leader.shutdown().await.unwrap();
    outsider.shutdown().await.unwrap();
}
