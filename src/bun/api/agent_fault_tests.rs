//! An agent runs a game day as an agent (#2845): the fault-only grant on a
//! namespace-scoped agent token, through the real router and a one-node
//! council. The refusals matter most, so most of these are refusals.

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::tests::{named_user_token, seeded_council, setup_with_auth_leases_events_and_council};
use super::*;
use crate::bun::audit::{AuditFilter, AuditLimits, AuditLog, AuditRecord};
use crate::bun::events::EventStore;
use crate::sesame::types::{ApiRole, FaultGrant, TokenKind, TokenScope};
use crate::testkit::safety::OperationPermission;

/// A cluster with `web` and `api` in `shop-staging` and `web` in `shop`.
struct GameDay {
    app: Router,
    log: AuditLog,
    /// `holmes-chaos`: an agent token, `deployer`, scoped to
    /// `shop-staging`, with the fault grant alice made.
    chaos: String,
    /// `holmes`: the same without the grant.
    plain: String,
    /// `loose`: an agent token with the grant and no namespace scope,
    /// which `relish token create` refuses to make; stored directly.
    loose: String,
    /// `short`: like `holmes-chaos`, but expiring in two minutes.
    short: String,
    /// A human admin.
    alice: String,
    /// The one-node council behind the router, for state a request can't
    /// make, such as a lease that lapsed.
    council: Arc<crate::council::CouncilNode>,
    _directory: tempfile::TempDir,
    _shutdown: tokio_util::sync::CancellationToken,
}

/// A node that lets people and agents inject workload faults.
fn agent_chaos_policy() -> crate::bun::capabilities::StaticCapabilities {
    crate::bun::capabilities::StaticCapabilities {
        test_policy: crate::testkit::safety::ClusterTestPolicy {
            safety_class: crate::testkit::safety::ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                OperationPermission::InjectWorkloadFaults,
                OperationPermission::InjectAgentWorkloadFaults,
            ]),
            ..crate::testkit::safety::ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    }
}

fn agent_token(
    name: &str,
    namespaces: Option<Vec<&str>>,
    grant: bool,
    expires_in: Option<std::time::Duration>,
) -> crate::sesame::token::CreatedToken {
    let mut created = crate::sesame::token::create_token(
        name,
        ApiRole::Deployer,
        TokenScope {
            apps: None,
            namespaces: namespaces.map(|list| list.into_iter().map(str::to_string).collect()),
        },
        expires_in.map(|lifetime| std::time::SystemTime::now() + lifetime),
    )
    .unwrap();
    created.token.kind = TokenKind::Agent;
    if grant {
        created.token.fault_grant = Some(FaultGrant {
            sponsor: "alice".to_string(),
            sponsor_principal: "token:alice".to_string(),
        });
    }
    created
}

async fn game_day(
    tag: &str,
    capabilities: crate::bun::capabilities::StaticCapabilities,
) -> GameDay {
    let council = seeded_council(tag).await;
    for (name, namespace) in [
        ("web", "shop-staging"),
        ("api", "shop-staging"),
        ("web", "shop"),
    ] {
        let mut spec: Box<crate::config::app::AppSpec> =
            Box::new(toml::from_str("image = \"web:1.4\"\nreplicas = 3").unwrap());
        spec.namespace = Some(namespace.to_string());
        council
            .write(crate::council::types::RaftRequest::AppSpec {
                app_id: crate::meat::AppId::new(name, namespace),
                spec,
            })
            .await
            .unwrap();
    }
    let hour = Some(std::time::Duration::from_secs(3600));
    let chaos = agent_token("holmes-chaos", Some(vec!["shop-staging"]), true, hour);
    let plain = agent_token("holmes", Some(vec!["shop-staging"]), false, hour);
    let loose = agent_token("loose", None, true, hour);
    let short = agent_token(
        "short",
        Some(vec!["shop-staging"]),
        true,
        Some(std::time::Duration::from_secs(120)),
    );
    let (alice_token, alice) = named_user_token("alice", ApiRole::Admin);
    let directory = tempfile::tempdir().unwrap();
    let log = AuditLog::open(
        directory.path().join("audit"),
        AuditLimits::from_total(1 << 20),
    )
    .unwrap();
    let mut store = EventStore::new();
    store.set_audit_log(log.clone());
    let events = Arc::new(RwLock::new(store));
    let tokens = vec![
        chaos.token,
        plain.token,
        loose.token,
        short.token,
        alice_token,
    ];
    for token in &tokens {
        council
            .write(crate::council::RaftRequest::CreateApiToken(token.clone()))
            .await
            .unwrap();
    }
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        tokens,
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        capabilities,
        None,
        Some(events),
        Some(council.clone()),
    )
    .await;
    GameDay {
        app,
        log,
        chaos: chaos.plaintext,
        plain: plain.plaintext,
        loose: loose.plaintext,
        short: short.plaintext,
        alice,
        council,
        _directory: directory,
        _shutdown: shutdown,
    }
}

/// A workload fault on `service` in `namespace`, with `changes` laid over
/// the defaults: a DNS fault for a minute, acknowledged.
fn fault(service: &str, namespace: &str, changes: serde_json::Value) -> String {
    let mut body = serde_json::json!({
        "fault_type": {"type": "DnsNxdomain"},
        "target_service": service,
        "namespace": namespace,
        "target_instance": null,
        "target_node": null,
        "duration": {"secs": 60, "nanos": 0},
        "injected_by": "whoever the body says",
        "reason": "game day",
        "include_leader": false,
        "override_safety": false,
        "acknowledged": true,
    });
    if let (Some(body), Some(changes)) = (body.as_object_mut(), changes.as_object()) {
        for (key, value) in changes {
            body.insert(key.clone(), value.clone());
        }
    }
    body.to_string()
}

impl GameDay {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        bearer: &str,
        body: String,
    ) -> (StatusCode, serde_json::Value) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(
                "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::json!(String::from_utf8_lossy(&bytes)));
        (status, json)
    }

    async fn inject(&self, bearer: &str, body: String) -> (StatusCode, serde_json::Value) {
        self.send("POST", "/v1/fault", bearer, body).await
    }

    async fn lease(&self, bearer: &str, target: serde_json::Value) {
        let body = serde_json::json!({"target": target, "purpose": "game day"});
        let (status, answer) = self
            .send("POST", "/v1/leases", bearer, body.to_string())
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    async fn lease_staging(&self, bearer: &str) {
        self.lease(
            bearer,
            serde_json::json!({"kind": "namespace", "namespace": "shop-staging"}),
        )
        .await;
    }

    async fn faults(&self) -> Vec<crate::smoker::types::FaultSummary> {
        let (status, body) = self
            .send("GET", "/v1/fault", &self.alice, String::new())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body).unwrap()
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

/// The whole path: a person mints the grant, the agent takes a lease on
/// its namespace and injects; the fault and its audit record say an agent
/// did it, and name the person who made the token.
#[tokio::test]
async fn an_agent_with_the_fault_grant_and_a_lease_injects_in_its_namespace() {
    let day = game_day("agent-fault-path", agent_chaos_policy()).await;
    day.lease_staging(&day.chaos).await;
    let (status, body) = day
        .inject(
            &day.chaos,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let faults = day.faults().await;
    assert_eq!(faults.len(), 1, "{faults:?}");
    assert_eq!(faults[0].injected_by, "holmes-chaos");
    let author = faults[0]
        .author
        .clone()
        .expect("the fault names its author");
    assert_eq!(author.kind, TokenKind::Agent);
    assert_eq!(author.sponsor.as_deref(), Some("alice"));

    let injected = day.records("fault.injected").await;
    assert_eq!(injected.len(), 1, "{injected:?}");
    assert_eq!(
        injected[0].principal_kind,
        crate::sesame::types::PrincipalKind::Agent
    );
    assert_eq!(injected[0].details["author_kind"], "agent");
    assert_eq!(injected[0].details["sponsor"], "alice");
    assert_eq!(injected[0].details["token_name"], "holmes-chaos");
}

/// Without the grant an agent token is what it always was: read-only on
/// the fault routes, pointed at proposing.
#[tokio::test]
async fn an_agent_token_without_the_grant_still_only_proposes() {
    let day = game_day("agent-fault-no-grant", agent_chaos_policy()).await;
    day.lease_staging(&day.plain).await;
    let (status, body) = day
        .inject(
            &day.plain,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("relish agent propose"), "{body}");
    assert!(day.faults().await.is_empty());
}

/// The agent must hold a lease on the app or its namespace when it
/// injects, and a lease on another app doesn't count.
#[tokio::test]
async fn the_grant_needs_a_lease_on_the_app_or_its_namespace() {
    let day = game_day("agent-fault-lease", agent_chaos_policy()).await;
    let web = || fault("web", "shop-staging", serde_json::json!({}));
    let (status, body) = day.inject(&day.chaos, web()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.to_string().contains("relish agent lease take"),
        "{body}"
    );

    day.lease(
        &day.chaos,
        serde_json::json!({"kind": "app", "namespace": "shop-staging", "app": "api"}),
    )
    .await;
    let (status, body) = day.inject(&day.chaos, web()).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a lease on api isn't one on web: {body}"
    );

    day.lease(
        &day.chaos,
        serde_json::json!({"kind": "app", "namespace": "shop-staging", "app": "web"}),
    )
    .await;
    let (status, body) = day.inject(&day.chaos, web()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A lease that lapsed mid game day is the likeliest reason an agent's
/// second experiment is refused: a lease lasts two minutes unless taken
/// with `--ttl`. The refusal says so, and how to keep the next one.
#[tokio::test]
async fn a_lapsed_lease_refusal_says_it_lapsed_and_how_to_keep_the_next() {
    let day = game_day("agent-fault-lapsed", agent_chaos_policy()).await;
    // A live lease on `api` gives the agent's holder identity as the API
    // records it; the lapsed one on the namespace is written ten minutes
    // in the past, with the shortest lifetime.
    day.lease(
        &day.chaos,
        serde_json::json!({"kind": "app", "namespace": "shop-staging", "app": "api"}),
    )
    .await;
    let holder = day
        .council
        .read_desired(|desired| {
            desired
                .agent_leases
                .leases
                .values()
                .next()
                .map(|lease| lease.holder.clone())
        })
        .await
        .unwrap();
    let now = crate::testkit::lease::now_unix_millis();
    day.council
        .write(crate::council::RaftRequest::LeaseTake {
            request: crate::proposal::lease::LeaseRequest {
                target: crate::proposal::lease::LeaseTarget::namespace("shop-staging"),
                holder,
                purpose: "game day".to_string(),
                ttl_ms: crate::proposal::lease::MIN_LEASE_TTL_MS,
            },
            observed_at_unix_ms: now - 10 * 60 * 1000,
        })
        .await
        .unwrap();

    let (status, body) = day
        .inject(
            &day.chaos,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let text = body.to_string();
    assert!(text.contains("namespace:shop-staging lapsed"), "{body}");
    assert!(
        text.contains("relish agent lease take namespace shop-staging") && text.contains("--ttl"),
        "{body}"
    );
    assert!(
        text.contains("relish agent lease renew namespace shop-staging --ttl"),
        "{body}"
    );
    assert!(day.faults().await.is_empty());
}

/// Without any lease of its own on the app, the refusal names no lapse.
#[tokio::test]
async fn a_refusal_with_no_lease_at_all_mentions_no_lapse() {
    let day = game_day("agent-fault-never-leased", agent_chaos_policy()).await;
    let (status, body) = day
        .inject(
            &day.chaos,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.to_string().contains("lapsed"), "{body}");
}

/// A person's `--break-lease` stops new injections at once.
#[tokio::test]
async fn breaking_the_agents_lease_stops_new_injections() {
    let day = game_day("agent-fault-break", agent_chaos_policy()).await;
    day.lease_staging(&day.chaos).await;
    let web = || fault("web", "shop-staging", serde_json::json!({}));
    assert_eq!(day.inject(&day.chaos, web()).await.0, StatusCode::OK);
    let target = serde_json::json!({"target": {"kind": "namespace", "namespace": "shop-staging"}});
    let (status, body) = day
        .send("POST", "/v1/leases/break", &day.alice, target.to_string())
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = day.inject(&day.chaos, web()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// The grant reaches only the namespaces the token names.
#[tokio::test]
async fn the_grant_stays_in_its_namespaces() {
    let day = game_day("agent-fault-scope", agent_chaos_policy()).await;
    day.lease_staging(&day.chaos).await;
    let (status, body) = day
        .inject(&day.chaos, fault("web", "shop", serde_json::json!({})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(day.faults().await.is_empty());
}

/// An agent token with the grant and no namespace scope can't be made,
/// and one that somehow exists injects nothing.
#[tokio::test]
async fn an_unscoped_agent_token_with_the_grant_injects_nothing() {
    let day = game_day("agent-fault-unscoped", agent_chaos_policy()).await;
    day.lease_staging(&day.loose).await;
    let (status, body) = day
        .inject(
            &day.loose,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("namespaces"), "{body}");
}

/// Letting people run chaos doesn't let agents: the node needs
/// `inject_agent_workload_faults` too, and says so.
#[tokio::test]
async fn a_node_without_the_agent_operation_refuses_the_grant() {
    let day = game_day(
        "agent-fault-node-policy",
        super::tests::workload_fault_static_capabilities(),
    )
    .await;
    day.lease_staging(&day.chaos).await;
    let (status, body) = day
        .inject(
            &day.chaos,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.to_string().contains("inject_agent_workload_faults"),
        "{body}"
    );
    // A person on the same node still runs chaos.
    let (status, body) = day
        .inject(
            &day.alice,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Overrides and node faults are refused for an agent token even with
/// every grant in place.
#[tokio::test]
async fn overrides_and_node_faults_are_refused_for_an_agent() {
    let day = game_day("agent-fault-rails", agent_chaos_policy()).await;
    day.lease_staging(&day.chaos).await;
    for changes in [
        serde_json::json!({"include_leader": true}),
        serde_json::json!({"override_safety": true}),
        serde_json::json!({
            "fault_type": {"type": "NodeDrain"},
            "target_service": "",
            "namespace": null,
            "target_node": "node-a",
        }),
        serde_json::json!({
            "fault_type": {"type": "CouncilPartition", "peers": ["node-b"]},
            "target_service": "",
            "namespace": null,
            "target_node": "node-a",
        }),
    ] {
        let (status, body) = day
            .inject(&day.chaos, fault("web", "shop-staging", changes.clone()))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{changes}: {body}");
    }
    assert!(day.faults().await.is_empty());
}

/// An agent's fault is short: five minutes when none is asked for, fifteen
/// at most, never past the token's own expiry. A longer one is refused, not
/// shortened, so the agent knows.
#[tokio::test]
async fn agent_faults_are_short_and_never_outlive_the_token() {
    let day = game_day("agent-fault-duration", agent_chaos_policy()).await;
    day.lease(
        &day.chaos,
        serde_json::json!({"kind": "app", "namespace": "shop-staging", "app": "web"}),
    )
    .await;
    day.lease(
        &day.short,
        serde_json::json!({"kind": "app", "namespace": "shop-staging", "app": "api"}),
    )
    .await;
    let (status, body) = day
        .inject(
            &day.chaos,
            fault(
                "web",
                "shop-staging",
                serde_json::json!({"duration": {"secs": 16 * 60, "nanos": 0}}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("15 minutes"), "{body}");

    let (status, body) = day
        .inject(
            &day.chaos,
            fault(
                "web",
                "shop-staging",
                serde_json::json!({"duration": {"secs": 0, "nanos": 0}}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["duration_secs"], 300, "{body}");

    // `short` expires in two minutes, so a five-minute fault would outlive it.
    let (status, body) = day
        .inject(
            &day.short,
            fault(
                "api",
                "shop-staging",
                serde_json::json!({"duration": {"secs": 300, "nanos": 0}}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("expires"), "{body}");
}

/// Clearing gives capacity back, so the granted agent clears any workload
/// fault in its scope, a person's included; outside its scope it clears
/// nothing, and without the grant it still proposes `clear-fault`.
#[tokio::test]
async fn the_granted_agent_clears_every_workload_fault_in_its_scope_and_no_other() {
    let day = game_day("agent-fault-clear", agent_chaos_policy()).await;
    for (service, namespace) in [("web", "shop-staging"), ("web", "shop")] {
        let (status, body) = day
            .inject(&day.alice, fault(service, namespace, serde_json::json!({})))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let id_in = |namespace: &'static str, faults: &[crate::smoker::types::FaultSummary]| {
        faults
            .iter()
            .find(|fault| fault.namespace.as_deref() == Some(namespace))
            .map(|fault| fault.id)
            .unwrap()
    };
    let faults = day.faults().await;
    let production = id_in("shop", &faults);

    let (status, body) = day
        .send(
            "DELETE",
            "/v1/fault?namespace=shop-staging",
            &day.plain,
            String::new(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = day
        .send(
            "DELETE",
            &format!("/v1/fault/{production}"),
            &day.chaos,
            String::new(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = day
        .send(
            "DELETE",
            "/v1/fault?namespace=shop-staging",
            &day.chaos,
            String::new(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let left = day.faults().await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].namespace.as_deref(), Some("shop"));

    let cleared = day.records("fault.cleared-in-scope").await;
    assert_eq!(cleared[0].details["author_kind"], "agent");
    assert_eq!(cleared[0].details["sponsor"], "alice");
}

// The agent's refusals of a node fault's clear are in
// `cluster_routing_tests`, whose fake agents can hold a node fault:
// `an_agent_never_clears_a_node_fault` and
// `a_forwarded_agent_clear_is_judged_by_the_node_that_holds_the_fault`.

/// An owner node repeats the agent's rails: a share of a routed fault that
/// another node forwards (`?injection_node=..&injection_id=..`, its
/// `target_node` naming the owner) carries the caller's own credential, so
/// a request sent straight to an owner, dressed as a forwarded share, gets
/// no further than it would at the entry node. Without a lease it's
/// refused, and with one an override still is.
#[tokio::test]
async fn an_owner_node_refuses_a_forwarded_share_the_entry_node_would_refuse() {
    let day = game_day("agent-fault-owner", agent_chaos_policy()).await;
    let share = "/v1/fault?injection_node=node-b&injection_id=7";
    let owned = serde_json::json!({"target_node": "node-a"});
    let (status, body) = day
        .send(
            "POST",
            share,
            &day.chaos,
            fault("web", "shop-staging", owned.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("lease"), "{body}");

    day.lease_staging(&day.chaos).await;
    let (status, body) = day
        .send(
            "POST",
            share,
            &day.chaos,
            fault(
                "web",
                "shop-staging",
                serde_json::json!({"target_node": "node-a", "override_safety": true}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("override"), "{body}");

    let (status, body) = day
        .send("POST", share, &day.chaos, fault("web", "shop", owned))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(day.faults().await.is_empty());
}

/// `relish agent fault clear ID`, as the command sends it: it reads the
/// cluster's faults, finds the node that holds the id and sends the clear
/// with `?node=OWNER`. That query only routes, so the granted agent clears
/// its own fault by id, and is still refused a fault outside its
/// namespaces.
#[tokio::test]
async fn the_granted_agent_clears_its_fault_by_id_as_relish_sends_it() {
    use crate::relish::agent::fault::{ClearArgs, InjectArgs, InjectKind, clear, inject};
    let day = game_day("agent-fault-clear-by-id", agent_chaos_policy()).await;
    day.lease_staging(&day.chaos).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = day.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let chaos = crate::relish::client::BunClient::new_with_token(&url, Some(&day.chaos));
    let args = InjectArgs {
        kind: InjectKind::Dns,
        app: "api".to_string(),
        namespace: "shop-staging".to_string(),
        value: None,
        from: None,
        instance: None,
        count: None,
        duration: None,
        reason: "can the agent clean up by id?".to_string(),
    };

    let id = inject(&chaos, &args).await.unwrap().data.fault.id;
    let by_id = ClearArgs {
        id: Some(id),
        namespace: None,
    };
    let cleared = clear(&chaos, &by_id).await;
    assert!(cleared.is_ok(), "{cleared:?}");
    assert!(day.faults().await.is_empty());

    // The same request, spelled out: the id and the node that holds it.
    let id = inject(&chaos, &args).await.unwrap().data.fault.id;
    let listed = chaos.list_cluster_faults().await.unwrap();
    let owner = listed.faults[0]
        .node
        .clone()
        .expect("the listing names the owner");
    let (status, body) = day
        .send(
            "DELETE",
            &format!("/v1/fault/{id}?node={owner}&acknowledged=true"),
            &day.chaos,
            String::new(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(day.faults().await.is_empty());

    // A person's fault in another namespace stays theirs.
    let (status, body) = day
        .inject(&day.alice, fault("web", "shop", serde_json::json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let production = day.faults().await[0].id;
    let refused = clear(
        &chaos,
        &ClearArgs {
            id: Some(production),
            namespace: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        refused.code,
        crate::relish::agent::ErrorCode::Forbidden,
        "{refused:?}"
    );
    assert_eq!(day.faults().await.len(), 1);
}

/// The kill switch: revoking the agent token clears every fault it
/// injected, and only those.
#[tokio::test]
async fn revoking_the_agent_token_clears_its_faults_and_only_its_faults() {
    let day = game_day("agent-fault-revoke", agent_chaos_policy()).await;
    day.lease_staging(&day.chaos).await;
    let (status, body) = day
        .inject(
            &day.chaos,
            fault("web", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = day
        .inject(
            &day.alice,
            fault("api", "shop-staging", serde_json::json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(day.faults().await.len(), 2);

    let (status, body) = day
        .send(
            "POST",
            "/v1/token/revoke",
            &day.alice,
            serde_json::json!({"name": "holmes-chaos"}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let left = day.faults().await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].injected_by, "alice");
    let cleared = day.records("fault.cleared-on-revoke").await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].details["revoked_token"], "holmes-chaos");
}

/// `relish token create --agent --faults`: the grant needs `--agent`,
/// `--role deployer` and `--namespaces`, and stores the person who made it.
#[tokio::test]
async fn the_fault_grant_needs_an_agent_deployer_scoped_to_namespaces() {
    let day = game_day("agent-fault-mint", agent_chaos_policy()).await;
    let create = |body: serde_json::Value| {
        day.send("POST", "/v1/token/create", &day.alice, body.to_string())
    };
    for (body, says) in [
        (
            serde_json::json!({"name": "a1", "role": "deployer", "faults": true, "namespaces": ["shop-staging"]}),
            "--agent",
        ),
        (
            serde_json::json!({"name": "a2", "role": "read-only", "agent": true, "faults": true, "namespaces": ["shop-staging"]}),
            "deployer",
        ),
        (
            serde_json::json!({"name": "a3", "role": "deployer", "agent": true, "faults": true}),
            "--namespaces",
        ),
    ] {
        let (status, answer) = create(body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        assert!(answer.to_string().contains(says), "{body}: {answer}");
    }
    let (status, answer) = create(serde_json::json!({
        "name": "game-day", "role": "deployer", "agent": true, "faults": true,
        "namespaces": ["shop-staging"], "ttl_seconds": 7200,
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["faults"], true);
    let created = day.records("token.created").await;
    let record = created
        .iter()
        .find(|record| record.details["token"] == "game-day")
        .unwrap();
    assert_eq!(record.details["faults"], "true");
}

/// The write routes an agent token may not use, read from the router's
/// own source so a new route is covered the day it's added.
fn write_routes() -> Vec<(&'static str, String)> {
    const SOURCE: &str = include_str!("../api.rs");
    let mut routes = Vec::new();
    let mut rest = SOURCE;
    while let Some(start) = rest.find(".route(") {
        rest = &rest[start + ".route(".len()..];
        let end = rest.find(".route(").unwrap_or(rest.len());
        let call = &rest[..end];
        let Some(path) = call.split('"').nth(1) else {
            continue;
        };
        if !path.starts_with('/') {
            continue;
        }
        for (method, marker) in [
            ("POST", "post("),
            ("PUT", "put("),
            ("DELETE", "delete("),
            ("PATCH", "patch("),
        ] {
            if call.contains(marker) {
                let concrete = path
                    .split('/')
                    .map(|part| if part.starts_with('{') { "x" } else { part })
                    .collect::<Vec<_>>()
                    .join("/");
                routes.push((method, concrete));
            }
        }
    }
    routes.sort();
    routes.dedup();
    routes
}

/// The grant opens the workload fault routes and nothing else: on every
/// other write route the granted token gets the answer the same agent
/// token without the grant gets. Each runs on its own cluster, so neither
/// sees the other's writes.
#[tokio::test]
async fn the_grant_opens_the_fault_routes_and_no_other_write_route() {
    let routes = write_routes();
    assert!(routes.len() > 50, "the route reader found only {routes:?}");
    let granted = game_day("agent-fault-routes-granted", agent_chaos_policy()).await;
    let plain = game_day("agent-fault-routes-plain", agent_chaos_policy()).await;
    granted.lease_staging(&granted.chaos).await;
    plain.lease_staging(&plain.plain).await;
    let mut differ = Vec::new();
    for (method, path) in &routes {
        if path.starts_with("/v1/fault") {
            continue;
        }
        let ask = |day: &GameDay, bearer: String| {
            let method = *method;
            let path = path.clone();
            let app = day.app.clone();
            async move {
                let request = axum::http::Request::builder()
                    .method(method)
                    .uri(&path)
                    .header("authorization", format!("Bearer {bearer}"))
                    .header("content-type", "application/json")
                    .extension(axum::extract::ConnectInfo(
                        "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::from("{}"))
                    .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), app.oneshot(request))
                    .await
                    .map(|response| response.unwrap().status())
                    .ok()
            }
        };
        let with = ask(&granted, granted.chaos.clone()).await;
        let without = ask(&plain, plain.plain.clone()).await;
        if with != without {
            differ.push(format!(
                "{method} {path}: {with:?} with the grant, {without:?} without"
            ));
        }
        assert!(
            with.is_none_or(
                |status| !status.is_success() || without.is_some_and(|other| other.is_success())
            ),
            "{method} {path} let the granted agent in"
        );
    }
    assert!(differ.is_empty(), "the grant changed: {differ:#?}");
}

/// `relish agent fault inject` and `clear` over real HTTP (#2845): the
/// granted agent injects under its lease and cleans up after itself; the
/// same command with an agent token without the grant is `forbidden`.
#[tokio::test]
async fn the_agent_fault_commands_inject_and_clear_over_http() {
    use crate::relish::agent::fault::{ClearArgs, InjectArgs, InjectKind, clear, inject};
    let day = game_day("agent-fault-commands", agent_chaos_policy()).await;
    day.lease_staging(&day.chaos).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = day.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let args = InjectArgs {
        // DNS, because a delay needs Linux traffic control, which this
        // portable test hasn't got.
        kind: InjectKind::Dns,
        app: "api".to_string(),
        namespace: "shop-staging".to_string(),
        value: None,
        from: None,
        instance: None,
        count: None,
        duration: None,
        reason: "does checkout hold its SLO with a slow api?".to_string(),
    };
    let plain = crate::relish::client::BunClient::new_with_token(&url, Some(&day.plain));
    let refused = inject(&plain, &args).await.unwrap_err();
    assert_eq!(
        refused.code,
        crate::relish::agent::ErrorCode::Forbidden,
        "{refused:?}"
    );

    let chaos = crate::relish::client::BunClient::new_with_token(&url, Some(&day.chaos));
    let injected = inject(&chaos, &args).await.unwrap();
    assert_eq!(injected.data.fault.injected_by, "holmes-chaos");
    assert_eq!(injected.data.fault.duration_seconds, Some(300));
    assert_eq!(day.faults().await.len(), 1);

    let cleared = clear(
        &chaos,
        &ClearArgs {
            id: None,
            namespace: Some("shop-staging".to_string()),
        },
    )
    .await
    .unwrap();
    assert!(!cleared.data.cleared.is_empty());
    assert!(day.faults().await.is_empty());
}
