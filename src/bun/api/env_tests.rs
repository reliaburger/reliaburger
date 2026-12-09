//! `POST /v1/env/{app}/{namespace}` through the real router (#2858): the
//! change goes into the app's stored spec through the apply's own path, so
//! it's a deploy like any other. It's refused for a token that may not
//! deploy the app, for an app GitOps manages unless forced, and for a
//! change that names nothing or a key the app doesn't have. The audit
//! record names the keys, never a value.

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::tests::{named_user_token, seeded_council, setup_with_auth_leases_events_and_council};
use super::*;
use crate::bun::audit::{AuditFilter, AuditLimits, AuditLog, AuditRecord};
use crate::bun::events::EventStore;
use crate::config::Replicas;
use crate::config::types::EnvValue;
use crate::meat::AppId;
use crate::sesame::types::{ApiRole, TokenScope};

const WEB: &str = "[app.web]\nimage = \"web:1\"\nreplicas = 2\nnamespace = \"shop\"\n\
                   [app.web.env]\nPOOL_SIZE = \"5\"\nDEBUG = \"1\"\n";

struct Cluster {
    app: Router,
    council: Arc<crate::council::CouncilNode>,
    log: AuditLog,
    admin: String,
    deployer: String,
    reader: String,
    other_namespace: String,
    _directory: tempfile::TempDir,
    _shutdown: tokio_util::sync::CancellationToken,
}

async fn cluster(tag: &str) -> Cluster {
    let council = seeded_council(tag).await;
    let (admin_token, admin) = named_user_token("operator", ApiRole::Admin);
    let (deployer_token, deployer) = named_user_token("alice", ApiRole::Deployer);
    let (reader_token, reader) = named_user_token("reader", ApiRole::ReadOnly);
    let scoped = crate::sesame::token::create_token(
        "billing-bot",
        ApiRole::Deployer,
        TokenScope {
            apps: None,
            namespaces: Some(vec!["billing".to_string()]),
        },
        None,
    )
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let log = AuditLog::open(
        directory.path().join("audit"),
        AuditLimits::from_total(1 << 20),
    )
    .unwrap();
    let mut store = EventStore::new();
    store.set_audit_log(log.clone());
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin_token, deployer_token, reader_token, scoped.token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::new(RwLock::new(store))),
        Some(Arc::clone(&council)),
    )
    .await;
    let cluster = Cluster {
        app,
        council,
        log,
        admin,
        deployer,
        reader,
        other_namespace: scoped.plaintext,
        _directory: directory,
        _shutdown: shutdown,
    };
    let (status, body) = cluster
        .post("/v1/apply", &cluster.admin, "[namespace.shop]\n")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    cluster
}

impl Cluster {
    async fn post(&self, uri: &str, bearer: &str, body: &str) -> (StatusCode, String) {
        let request = axum::http::Request::post(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .extension(axum::extract::ConnectInfo(
                "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Apply `manifest` as the deployer and check it committed.
    async fn apply(&self, manifest: &str) {
        let (status, body) = self.post("/v1/apply", &self.deployer, manifest).await;
        assert!(body.contains("committed"), "{status}: {body}");
    }

    async fn set_env(&self, bearer: &str, uri: &str, body: &str) -> (StatusCode, String) {
        self.post(uri, bearer, body).await
    }

    async fn web(&self) -> crate::config::AppSpec {
        self.council.desired_state().await.apps[&AppId::new("web", "shop")].clone()
    }

    async fn env(&self) -> Vec<(String, String)> {
        self.web()
            .await
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str().to_string()))
            .collect()
    }

    async fn records(&self, action: &str) -> Vec<AuditRecord> {
        self.log
            .query(AuditFilter {
                action: Some(action.to_string()),
                ..AuditFilter::default()
            })
            .await
            .unwrap()
    }
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// Adding, changing and unsetting keys commits a new spec through the
/// apply's path and keeps the rest of it: the image and the count stay
/// what they were. What a plan compares the file with moves too, and the
/// next apply of the file puts back the file's env.
#[tokio::test]
async fn set_env_adds_changes_and_unsets_keys_as_a_deploy() {
    let cluster = cluster("env-spec").await;
    cluster.apply(WEB).await;

    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"POOL_SIZE":"12","REGION":"eu"},"unset":["DEBUG"]}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("committed"), "{body}");
    assert_eq!(
        cluster.env().await,
        pairs(&[("POOL_SIZE", "12"), ("REGION", "eu")])
    );
    let web = cluster.web().await;
    assert_eq!(web.image.as_deref(), Some("web:1"));
    assert_eq!(web.replicas, Replicas::Fixed(2));
    let desired = cluster.council.desired_state().await;
    let web_id = AppId::new("web", "shop");
    let declared = desired
        .declared_apps
        .get(&web_id)
        .unwrap_or(&desired.apps[&web_id]);
    assert_eq!(
        declared.env.get("POOL_SIZE").map(EnvValue::as_str),
        Some("12")
    );

    cluster.apply(WEB).await;
    assert_eq!(
        cluster.env().await,
        pairs(&[("DEBUG", "1"), ("POOL_SIZE", "5")])
    );
}

/// The change is in the audit log under its own action, naming the keys
/// set and unset and never a value: a value may be a secret.
#[tokio::test]
async fn a_set_env_is_audited_by_key_without_its_values() {
    let cluster = cluster("env-audit").await;
    cluster.apply(WEB).await;
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"DB_PASSWORD":"hunter2","POOL_SIZE":"12"},"unset":["DEBUG"]}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("hunter2"), "{body}");
    let records = cluster.records("app.env_changed").await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].app.as_deref(), Some("web"));
    assert_eq!(records[0].namespace.as_deref(), Some("shop"));
    assert_eq!(records[0].details["env_set"], "DB_PASSWORD,POOL_SIZE");
    assert_eq!(records[0].details["env_unset"], "DEBUG");
    let record = serde_json::to_string(&records[0]).unwrap();
    assert!(!record.contains("hunter2"), "{record}");
    assert!(!record.contains("\"12\""), "{record}");
}

/// An encrypted value goes into the spec as the ciphertext it arrived as,
/// decrypted only where an instance starts, as `apply` keeps it.
#[tokio::test]
async fn an_encrypted_value_is_stored_as_ciphertext() {
    let cluster = cluster("env-encrypted").await;
    cluster.apply(WEB).await;
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"DB_PASSWORD":"ENC[AGE:c2VjcmV0]"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("c2VjcmV0"), "{body}");
    let web = cluster.web().await;
    assert!(web.env["DB_PASSWORD"].is_encrypted());
}

/// A change that names nothing, a key both set and unset, a key the app
/// doesn't have, a name an environment can't hold, an unknown app and a
/// body that isn't a change are each refused, and nothing moves.
#[tokio::test]
async fn a_change_that_cant_apply_is_refused_and_changes_nothing() {
    let cluster = cluster("env-refused").await;
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/ghost/shop",
            r#"{"set":{"A":"1"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    cluster.apply(WEB).await;
    for (bad, expected) in [
        ("", StatusCode::BAD_REQUEST),
        ("not json", StatusCode::BAD_REQUEST),
        (r#"{"set":{}}"#, StatusCode::BAD_REQUEST),
        (r#"{"env":{"A":"1"}}"#, StatusCode::BAD_REQUEST),
        (
            r#"{"set":{"DEBUG":"0"},"unset":["DEBUG"]}"#,
            StatusCode::BAD_REQUEST,
        ),
        (r#"{"unset":["NOT_THERE"]}"#, StatusCode::NOT_FOUND),
        (r#"{"set":{"A=B":"1"}}"#, StatusCode::BAD_REQUEST),
        (r#"{"set":{"":"1"}}"#, StatusCode::BAD_REQUEST),
    ] {
        let (status, body) = cluster
            .post("/v1/env/web/shop", &cluster.deployer, bad)
            .await;
        assert_eq!(status, expected, "{bad}: {body}");
    }
    assert_eq!(
        cluster.env().await,
        pairs(&[("DEBUG", "1"), ("POOL_SIZE", "5")])
    );
    assert!(cluster.records("app.env_changed").await.is_empty());
}

/// A read-only token can't change env, and nor can a token scoped to
/// another namespace.
#[tokio::test]
async fn a_token_that_may_not_deploy_the_app_is_refused() {
    let cluster = cluster("env-auth").await;
    cluster.apply(WEB).await;
    for bearer in [&cluster.reader, &cluster.other_namespace] {
        let (status, body) = cluster
            .set_env(bearer, "/v1/env/web/shop", r#"{"set":{"POOL_SIZE":"12"}}"#)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert_eq!(
        cluster.env().await,
        pairs(&[("DEBUG", "1"), ("POOL_SIZE", "5")])
    );
}

/// An app GitOps manages is refused without `?force=true`: the next sync
/// would undo the change.
#[tokio::test]
async fn an_app_gitops_manages_needs_force() {
    let cluster = cluster("env-gitops").await;
    let spec: crate::config::AppSpec =
        toml::from_str("image = \"web:1\"\nreplicas = 1\nnamespace = \"shop\"").unwrap();
    cluster
        .council
        .write(crate::council::types::RaftRequest::GitOpsWrite {
            term: cluster.council.current_term(),
            change: Box::new(crate::council::types::RaftRequest::AppSpec {
                app_id: AppId::new("web", "shop"),
                spec: Box::new(spec),
            }),
        })
        .await
        .unwrap();

    let change = r#"{"set":{"POOL_SIZE":"12"}}"#;
    let (status, body) = cluster
        .set_env(&cluster.deployer, "/v1/env/web/shop", change)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("--force"), "{body}");
    assert!(cluster.env().await.is_empty());

    let (status, body) = cluster
        .set_env(&cluster.deployer, "/v1/env/web/shop?force=true", change)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(cluster.env().await, pairs(&[("POOL_SIZE", "12")]));
}

/// A standalone node keeps no desired state to change, so it says how to
/// change env there instead.
#[tokio::test]
async fn a_standalone_node_says_to_change_the_file() {
    let (deployer_token, deployer) = named_user_token("alice", ApiRole::Deployer);
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![deployer_token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        None,
    )
    .await;
    let request = axum::http::Request::post("/v1/env/web/default")
        .header("authorization", format!("Bearer {deployer}"))
        .body(Body::from(r#"{"set":{"A":"1"}}"#))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(
        String::from_utf8_lossy(&bytes).contains("relish apply"),
        "{bytes:?}"
    );
    shutdown.cancel();
}
