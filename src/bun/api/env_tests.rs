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

    async fn get(&self, uri: &str, bearer: &str) -> (StatusCode, String) {
        let request = axum::http::Request::get(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .extension(axum::extract::ConnectInfo(
                "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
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

/// A change that names nothing, a key both set and unset, a name or value
/// an environment can't hold, an unknown app and a body that isn't a
/// change are each refused, and nothing moves.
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
        (r#"{"set":{"A":"x\u0000y"}}"#, StatusCode::BAD_REQUEST),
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

/// The tokens and permission blocks for the tests below: alice may deploy
/// but not run host code, and an admin applies what she may not.
const ALICE_DEPLOYS: &str = "[permission.alice]\nactions = [\"deploy\"]\napps = [\"*\"]\n";

/// A process app runs on the host, so its env is host code: `LD_PRELOAD`
/// alone loads a library into it. Changing it needs the `host-exec`
/// permission, as applying the app does, and a deployer whose permission
/// block grants only `deploy` is refused with the spec left alone.
#[tokio::test]
async fn a_host_apps_env_needs_the_host_exec_permission() {
    let cluster = cluster("env-host-exec").await;
    let (status, body) = cluster
        .post(
            "/v1/apply",
            &cluster.admin,
            &format!(
                "{ALICE_DEPLOYS}[app.tool]\nexec = \"/bin/sleep\"\nnamespace = \"shop\"\n{}",
                WEB
            ),
        )
        .await;
    assert!(body.contains("committed"), "{status}: {body}");

    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/tool/shop",
            r#"{"set":{"LD_PRELOAD":"/tmp/x.so"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let desired = cluster.council.desired_state().await;
    assert!(
        desired.apps[&AppId::new("tool", "shop")].env.is_empty(),
        "{body}"
    );
    assert!(cluster.records("app.env_changed").await.is_empty());

    // An image app's env stays a plain deploy for her.
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"POOL_SIZE":"12"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// `[redacted]` is what a spec read shows in place of a secret. Sent back
/// as a value, it would overwrite the secret with the placeholder, so it's
/// refused, as `apply` refuses it, and the secret stays.
#[tokio::test]
async fn the_redaction_placeholder_is_refused_and_the_secret_kept() {
    let cluster = cluster("env-placeholder").await;
    cluster
        .apply(&format!("{WEB}DB_PASSWORD = \"hunter2\"\n"))
        .await;
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"DB_PASSWORD":"[redacted]"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("[redacted]"), "{body}");
    assert_eq!(cluster.web().await.env["DB_PASSWORD"].as_str(), "hunter2");
}

/// A secret set through `set env` is a secret in every read afterwards:
/// the spec route shows `[redacted]` for it and the plain value for a
/// setting that isn't one.
#[tokio::test]
async fn a_secret_set_through_set_env_reads_redacted_in_the_spec() {
    let cluster = cluster("env-spec-read").await;
    cluster.apply(WEB).await;
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"DB_PASSWORD":"hunter2","POOL_SIZE":"12"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, spec) = cluster
        .get("/v1/apps/web/shop/spec", &cluster.deployer)
        .await;
    assert_eq!(status, StatusCode::OK, "{spec}");
    assert!(!spec.contains("hunter2"), "{spec}");
    let spec: serde_json::Value = serde_json::from_str(&spec).unwrap();
    let env = find_env(&spec).unwrap_or_else(|| panic!("no env in {spec}"));
    assert_eq!(env["DB_PASSWORD"], "[redacted]", "{spec}");
    assert_eq!(env["POOL_SIZE"], "12", "{spec}");
}

/// The `env` object anywhere in a spec read's answer.
fn find_env(value: &serde_json::Value) -> Option<&serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map
            .get("env")
            .filter(|env| env.is_object())
            .or_else(|| map.values().find_map(find_env)),
        serde_json::Value::Array(items) => items.iter().find_map(find_env),
        _ => None,
    }
}

/// Unsetting a key that isn't set succeeds and changes nothing, as
/// `kubectl set env X-` does, so a retry after a lost answer doesn't fail.
#[tokio::test]
async fn unsetting_a_key_that_isnt_set_succeeds() {
    let cluster = cluster("env-unset-missing").await;
    cluster.apply(WEB).await;
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"unset":["NOT_THERE"]}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        cluster.env().await,
        pairs(&[("DEBUG", "1"), ("POOL_SIZE", "5")])
    );
}

/// An env change that changes nothing leaves the stored spec as it was,
/// for an app whose file names no namespace too, so the retry it allows
/// restarts nothing.
#[tokio::test]
async fn a_change_that_changes_nothing_keeps_the_stored_spec() {
    let cluster = cluster("env-no-change").await;
    cluster
        .apply("[app.ctl]\nimage = \"ctl:1\"\n[app.ctl.env]\nDEBUG = \"1\"\n")
        .await;
    let ctl = AppId::new("ctl", "default");
    let before = cluster.council.desired_state().await.apps[&ctl].clone();
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/ctl/default",
            r#"{"unset":["NOT_THERE"]}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = cluster.council.desired_state().await.apps[&ctl].clone();
    assert_eq!(after, before);
}

/// A key longer than [`crate::config::env_change::MAX_KEY_BYTES`], or more keys in one
/// change than [`crate::config::env_change::MAX_KEYS`], is refused.
#[tokio::test]
async fn oversized_changes_are_refused() {
    let cluster = cluster("env-limits").await;
    cluster.apply(WEB).await;
    let long_key = "K".repeat(crate::config::env_change::MAX_KEY_BYTES + 1);
    let too_many: serde_json::Map<String, serde_json::Value> = (0
        ..=crate::config::env_change::MAX_KEYS)
        .map(|index| (format!("K{index}"), serde_json::json!("1")))
        .collect();
    let long_value = "v".repeat(crate::config::env_change::MAX_VALUE_BYTES + 1);
    for body in [
        serde_json::json!({ "set": { long_key: "1" } }),
        serde_json::json!({ "set": too_many }),
        serde_json::json!({ "set": { "BIG": long_value } }),
    ] {
        let (status, answer) = cluster
            .set_env(&cluster.deployer, "/v1/env/web/shop", &body.to_string())
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    }
    assert_eq!(
        cluster.env().await,
        pairs(&[("DEBUG", "1"), ("POOL_SIZE", "5")])
    );
}

/// An agent token proposes and never changes the cluster itself, here as
/// on `apply`: it gets 403 pointing at `relish agent propose`.
#[tokio::test]
async fn an_agent_token_is_refused() {
    let council = seeded_council("env-agent").await;
    let (admin_token, admin) = named_user_token("operator", ApiRole::Admin);
    let mut agent = crate::sesame::token::create_token(
        "holmes",
        ApiRole::Deployer,
        TokenScope::default(),
        None,
    )
    .unwrap();
    agent.token.kind = crate::sesame::types::TokenKind::Agent;
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin_token, agent.token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let post = |bearer: String, uri: &'static str, body: String| {
        let app = app.clone();
        async move {
            let request = axum::http::Request::post(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .extension(axum::extract::ConnectInfo(
                    "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::from(body))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let (status, body) = post(admin, "/v1/apply", format!("[namespace.shop]\n{WEB}")).await;
    assert!(body.contains("committed"), "{status}: {body}");
    let (status, body) = post(
        agent.plaintext.clone(),
        "/v1/env/web/shop",
        r#"{"set":{"POOL_SIZE":"12"}}"#.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // The hint is the exact command, so an agent needn't guess the kind.
    assert!(
        body.contains("relish agent propose set-env web KEY=VALUE --namespace shop --reason"),
        "{body}"
    );
    // The same token's apply is refused the same way.
    let (status, _) = post(agent.plaintext, "/v1/apply", WEB.to_string()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let env = &council.desired_state().await.apps[&AppId::new("web", "shop")].env;
    assert_eq!(env["POOL_SIZE"].as_str(), "5");
}

/// A token scoped to the app may change its env; one scoped to another
/// app in the same namespace may not.
#[tokio::test]
async fn an_app_scoped_token_changes_only_its_own_app() {
    let council = seeded_council("env-app-scope").await;
    let (admin_token, admin) = named_user_token("operator", ApiRole::Admin);
    let scoped = |name: &str, app: &str| {
        crate::sesame::token::create_token(
            name,
            ApiRole::Deployer,
            TokenScope {
                apps: Some(vec![app.to_string()]),
                namespaces: Some(vec!["shop".to_string()]),
            },
            None,
        )
        .unwrap()
    };
    let web_bot = scoped("web-bot", "web");
    let api_bot = scoped("api-bot", "api");
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin_token, web_bot.token, api_bot.token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let post = |bearer: String, uri: &'static str, body: String| {
        let app = app.clone();
        async move {
            let request = axum::http::Request::post(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .extension(axum::extract::ConnectInfo(
                    "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::from(body))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let (status, body) = post(admin, "/v1/apply", format!("[namespace.shop]\n{WEB}")).await;
    assert!(body.contains("committed"), "{status}: {body}");
    let change = r#"{"set":{"POOL_SIZE":"12"}}"#.to_string();
    let (status, body) = post(api_bot.plaintext, "/v1/env/web/shop", change.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = post(web_bot.plaintext, "/v1/env/web/shop", change).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let env = &council.desired_state().await.apps[&AppId::new("web", "shop")].env;
    assert_eq!(env["POOL_SIZE"].as_str(), "12");
}

/// A policy judges the changed spec as it judges an apply: a denial
/// answers 422, writes nothing and is audited as `policy.denied`.
#[tokio::test]
async fn a_policy_denial_is_refused_and_audited() {
    let cluster = cluster("env-policy").await;
    cluster.apply(WEB).await;
    let (status, body) = cluster
        .post(
            "/v1/apply",
            &cluster.admin,
            "[policy.no-preload]\ndeny = \"'LD_PRELOAD' in app.env\"\nmessage = \"no preloads\"\n",
        )
        .await;
    assert!(body.contains("committed"), "{status}: {body}");
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"LD_PRELOAD":"/tmp/x.so"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("no-preload"), "{body}");
    assert!(!cluster.web().await.env.contains_key("LD_PRELOAD"));
    let denied = cluster.records("policy.denied").await;
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(denied[0].details["policies"], "no-preload");
    assert_eq!(denied[0].details["token_name"], "alice");
}

/// No value reaches the cluster's event stream either: the events an env
/// change raises name the app, never what it set.
#[tokio::test]
async fn no_value_reaches_the_event_stream() {
    let cluster = cluster("env-events").await;
    cluster.apply(WEB).await;
    let (status, body) = cluster
        .set_env(
            &cluster.deployer,
            "/v1/env/web/shop",
            r#"{"set":{"DB_PASSWORD":"hunter2"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("hunter2"), "{body}");
    let (status, events) = cluster.get("/v1/events?limit=500", &cluster.admin).await;
    assert_eq!(status, StatusCode::OK, "{events}");
    assert!(events.contains("app.env_changed"), "{events}");
    assert!(!events.contains("hunter2"), "{events}");
}

/// An image app reaches the host too when it asks for a runtime knob or
/// bind-mounts a host path, so its env change needs `host-exec` as its
/// apply does (`needs_host_access` counts both), and nothing moves.
#[tokio::test]
async fn a_knob_or_host_path_app_needs_the_host_exec_permission() {
    let cluster = cluster("env-host-knob-path").await;
    let (status, body) = cluster
        .post(
            "/v1/apply",
            &cluster.admin,
            &format!(
                "{ALICE_DEPLOYS}\
                 [app.lb]\nimage = \"lb:1\"\nnamespace = \"shop\"\n\
                 [app.lb.runtime]\ncapabilities = [\"IPC_OWNER\"]\n\
                 [app.db]\nimage = \"db:1\"\nnamespace = \"shop\"\n\
                 [[app.db.volumes]]\npath = \"/data\"\nsource = \"/srv/data\"\n"
            ),
        )
        .await;
    assert!(body.contains("committed"), "{status}: {body}");

    for app in ["lb", "db"] {
        let (status, body) = cluster
            .set_env(
                &cluster.deployer,
                &format!("/v1/env/{app}/shop"),
                r#"{"set":{"LD_PRELOAD":"/tmp/x.so"}}"#,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{app}: {body}");
        let desired = cluster.council.desired_state().await;
        assert!(
            desired.apps[&AppId::new(app, "shop")].env.is_empty(),
            "{app}"
        );
    }
    assert!(cluster.records("app.env_changed").await.is_empty());
}

/// Two changes to different keys of one app at the same time both land
/// (#2872). Each reads the stored spec and writes back the whole of it, so
/// without anything ordering them the later write put back the spec the
/// earlier one replaced, and its key was lost.
#[tokio::test]
async fn concurrent_changes_to_different_keys_all_land() {
    let cluster = cluster("env-concurrent").await;
    cluster.apply(WEB).await;

    let keys = ["A", "B", "C", "D", "E", "F"];
    let changes = keys.iter().map(|key| {
        let body = format!(r#"{{"set":{{"{key}":"1"}}}}"#);
        let cluster = &cluster;
        async move {
            cluster
                .set_env(&cluster.deployer, "/v1/env/web/shop", &body)
                .await
        }
    });
    for (status, body) in futures_util::future::join_all(changes).await {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("committed"), "{body}");
    }
    let env = cluster.env().await;
    for key in keys {
        assert!(
            env.iter().any(|(name, value)| name == key && value == "1"),
            "{key} was lost: {env:?}"
        );
    }
    assert!(env.iter().any(|(name, _)| name == "POOL_SIZE"), "{env:?}");
}
