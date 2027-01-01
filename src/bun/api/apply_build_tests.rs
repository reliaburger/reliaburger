//! What `relish apply --build` relies on, through the real router: a token
//! that may not apply is refused in apply's own words before its build
//! starts, asking changes and records nothing, and a tag that was rebuilt
//! is bound again.

use super::tests::{named_user_token, seeded_council, setup_with_auth_leases_events_and_council};
use super::*;
use crate::bun::audit::{AuditFilter, AuditLimits, AuditLog};
use crate::bun::events::EventStore;
use crate::relish::client::BunClient;
use crate::relish::manifest::ManifestSource;
use crate::relish::{OutputFormat, apply_build, apply_wait};
use crate::sesame::types::{ApiRole, TokenKind, TokenScope};

const MANIFEST: &str = "[build.web]\ncontext = \".\"\ndestination = \"pickle://web:v1\"\n\
                        [app.web]\nimage = \"web:v1\"\n";

/// A node with a council, and what its tests ask about it.
struct Node {
    url: String,
    council: Arc<crate::council::CouncilNode>,
    log: AuditLog,
    _directory: tempfile::TempDir,
    _shutdown: tokio_util::sync::DropGuard,
}

async fn node(tag: &str, tokens: Vec<crate::sesame::types::ApiToken>) -> Node {
    let council = seeded_council(tag).await;
    let directory = tempfile::tempdir().unwrap();
    let limits = AuditLimits::from_total(1 << 20);
    let log = AuditLog::open(directory.path().join("audit"), limits).unwrap();
    let mut store = EventStore::new();
    store.set_audit_log(log.clone());
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        tokens,
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::new(RwLock::new(store))),
        Some(Arc::clone(&council)),
    )
    .await;
    Node {
        url: serve(app).await,
        council,
        log,
        _directory: directory,
        _shutdown: shutdown.drop_guard(),
    }
}

/// Serve `app` on a port of its own; its URL.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let service = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    url
}

/// `manifest` in a directory that is its own build context.
fn local(manifest: &str) -> (tempfile::TempDir, ManifestSource) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    let path = directory.path().join("app.toml");
    std::fs::write(&path, manifest).unwrap();
    (directory, ManifestSource::File(path))
}

#[tokio::test]
async fn an_agent_token_gets_applys_refusal_before_anything_is_built() {
    let (deployer_token, deployer) = named_user_token("alice", ApiRole::Deployer);
    let mut agent = crate::sesame::token::create_token(
        "holmes",
        ApiRole::Deployer,
        TokenScope::default(),
        None,
    )
    .unwrap();
    agent.token.kind = TokenKind::Agent;
    let node = node("apply-build-agent", vec![deployer_token, agent.token]).await;

    // A deployer gets past the question, which applies and records nothing.
    let client = BunClient::new_with_token(&node.url, Some(&deployer));
    client.check_may_apply().await.unwrap();
    assert!(node.council.desired_state().await.apps.is_empty());
    let records = node.log.query(AuditFilter::default()).await.unwrap();
    assert!(records.is_empty(), "{records:?}");

    let (_directory, source) = local(MANIFEST);
    // No registry answers here, so an upload would fail in other words.
    let client = BunClient::new_with_token(&node.url, Some(&agent.plaintext));
    let json = OutputFormat::Json;
    let stopped = apply_build::build_and_apply(&source, json, None, &client)
        .await
        .unwrap_err();
    let plain = apply_wait::apply_and_wait(&source, json, None, std::time::Duration::ZERO, &client)
        .await
        .unwrap_err();
    assert_eq!(stopped.error.to_string(), plain.to_string());
    let refusal = stopped.error.to_string();
    assert!(refusal.contains("relish agent propose"), "{refusal}");
    assert!(stopped.stages.is_none(), "no stage started");
    assert!(
        node.council
            .desired_state()
            .await
            .build_state
            .builds
            .is_empty()
    );
}

/// A token that may apply in its own namespace still can't build into
/// another's: the node refuses the build, and nothing is applied.
#[tokio::test]
async fn a_build_for_a_namespace_outside_the_tokens_scope_stops_before_the_apply() {
    let billing = crate::sesame::token::create_token(
        "billing-bot",
        ApiRole::Deployer,
        TokenScope {
            apps: None,
            namespaces: Some(vec!["billing".to_string()]),
        },
        None,
    )
    .unwrap();
    let node = node("apply-build-scope", vec![billing.token]).await;
    // A registry that takes any context, so the node's own answer decides.
    let registry = serve(Router::new().fallback(|| async { StatusCode::CREATED })).await;
    let client = BunClient::new_with_token(&node.url, Some(&billing.plaintext))
        .with_service_endpoints(crate::bun::capabilities::ServiceEndpoints {
            registry: Some(registry),
            ..Default::default()
        });
    let (_directory, source) = local(
        "[namespace.shop]\n[build.web]\ncontext = \".\"\nnamespace = \"shop\"\n\
         destination = \"pickle://shop/web:v1\"\n\
         [app.web]\nimage = \"web:v1\"\nnamespace = \"billing\"\n",
    );
    let stopped = apply_build::build_and_apply(&source, OutputFormat::Json, None, &client)
        .await
        .unwrap_err();
    assert!(
        matches!(
            stopped.error,
            crate::relish::RelishError::ApiError { status: 403, .. }
        ),
        "{:?}",
        stopped.error
    );
    let stages = stopped.stages.expect("its build was asked for");
    assert_eq!(stages.reached, apply_build::Stage::Build);
    assert!(node.council.desired_state().await.apps.is_empty());
}
