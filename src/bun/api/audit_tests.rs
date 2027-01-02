//! The audit trail through the real router (#685): which actions are
//! recorded, with what, and who may read them back.

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::audit::{AUDITED_ROUTES, HANDLER_AUDITED_ROUTES, UNAUDITED_ROUTES};
use super::tests::{
    council_of, lease_static_capabilities, named_user_token, seeded_council,
    seeded_council_with_init, setup_with_auth_leases_events_and_council,
    setup_with_auth_readiness_leases_and_events, workload_fault_static_capabilities,
};
use super::*;
use crate::bun::audit::{AuditFilter, AuditLimits, AuditListing, AuditLog, AuditRecord};
use crate::bun::events::EventStore;
use crate::sesame::types::ApiRole;

/// The address every test request comes from.
fn caller() -> std::net::SocketAddr {
    "203.0.113.9:40000".parse().unwrap()
}

/// An event store with a durable audit log in a temporary directory.
struct Audited {
    events: Arc<RwLock<EventStore>>,
    log: AuditLog,
    _directory: tempfile::TempDir,
}

fn audited() -> Audited {
    let directory = tempfile::tempdir().unwrap();
    let log = AuditLog::open(
        directory.path().join("audit"),
        AuditLimits::from_total(1 << 20),
    )
    .unwrap();
    let mut store = EventStore::new();
    store.set_audit_log(log.clone());
    Audited {
        events: Arc::new(RwLock::new(store)),
        log,
        _directory: directory,
    }
}

impl Audited {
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

/// Send one request as `bearer` from [`caller`], the way the server's
/// connection layer attaches the client's address.
async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: &str,
    body: &str,
) -> (StatusCode, String) {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .extension(axum::extract::ConnectInfo(caller()));
    if uri != "/v1/apply" && !body.is_empty() {
        request = request.header("content-type", "application/json");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn principal_of(token: &crate::sesame::types::ApiToken, plaintext: &str) -> String {
    crate::sesame::auth::authenticate(plaintext, std::slice::from_ref(token))
        .unwrap()
        .principal_id
}

/// A standalone router whose agent says yes to every exec and stop.
async fn answering_agent_router(
    tokens: Vec<crate::sesame::types::ApiToken>,
    events: Arc<RwLock<EventStore>>,
) -> Router {
    let (commands, mut receiver) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(command) = receiver.recv().await {
            match command {
                AgentCommand::Exec { response, .. } => {
                    let _ = response.send(Ok(crate::grill::ExecOutput {
                        output: "ok".into(),
                        exit_code: 0,
                        start_failure: None,
                    }));
                }
                AgentCommand::Stop { response, .. } => {
                    let _ = response.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    router(
        commands,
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
        Some(events),
    )
}

#[tokio::test]
async fn apply_records_an_audit_entry_with_namespace_and_principal() {
    let (token, plaintext) = named_user_token("alice", ApiRole::Deployer);
    let principal = principal_of(&token, &plaintext);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&audit.events)),
    )
    .await;
    let manifest = "[app.web]\nimage = \"test:v1\"\nnamespace = \"team-a\"\n";
    let (status, body) = call(&app, "POST", "/v1/apply", &plaintext, manifest).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let records = audit.records("app.applied").await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record.principal, principal);
    assert_eq!(record.namespace.as_deref(), Some("team-a"));
    assert_eq!(record.app.as_deref(), Some("web"));
    assert_eq!(
        record.details.get("token_name").map(String::as_str),
        Some("alice")
    );
    assert_eq!(
        record.details.get("workloads").map(String::as_str),
        Some("web@team-a")
    );
    assert_eq!(
        record.source_address.as_deref(),
        Some(caller().to_string().as_str())
    );
    // The ring and its live stream still show it.
    let ring = audit.events.read().await.recent(10, None, None);
    assert!(
        ring.iter()
            .any(|event| event.action.as_deref() == Some("app.applied"))
    );
    shutdown.cancel();
}

#[tokio::test]
async fn a_multi_app_apply_records_every_app_it_touched() {
    let (token, plaintext) = named_user_token("alice", ApiRole::Deployer);
    let (admin, admin_key) = named_user_token("root", ApiRole::Admin);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![token, admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&audit.events)),
    )
    .await;
    let manifest = "[app.frontend]\nimage = \"test:v1\"\n\n[app.backend]\nimage = \"test:v1\"\n";
    let (status, body) = call(&app, "POST", "/v1/apply", &plaintext, manifest).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let records = audit.records("app.applied").await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    // One record for the one request: no single app, every name in details.
    assert_eq!(record.app, None);
    assert_eq!(record.namespace.as_deref(), Some("default"));
    assert_eq!(
        record.details.get("workloads").map(String::as_str),
        Some("backend@default,frontend@default")
    );

    // Each app finds the record; an app the apply didn't touch doesn't.
    let (admin_status, listing) = call(&app, "GET", "/v1/audit?app=backend", &admin_key, "").await;
    assert_eq!(admin_status, StatusCode::OK, "{listing}");
    let listing: AuditListing = serde_json::from_str(&listing).unwrap();
    assert_eq!(listing.records.len(), 1, "{:?}", listing.records);
    let (_, listing) = call(&app, "GET", "/v1/audit?app=worker", &admin_key, "").await;
    let listing: AuditListing = serde_json::from_str(&listing).unwrap();
    assert!(listing.records.is_empty(), "{:?}", listing.records);
    shutdown.cancel();
}

#[test]
fn the_peer_query_carries_the_app_filter() {
    let filter = AuditFilter {
        app: Some("web&co".to_string()),
        ..AuditFilter::default()
    };
    assert!(
        super::audit::peer_audit_path(&filter).contains("app=web%26co"),
        "a peer that isn't told the app answers with records it should drop"
    );
}

#[test]
fn the_manifest_note_lists_every_workload_and_namespace() {
    let config = crate::config::Config::parse(
        "[app.web]\nimage = \"test:v1\"\nnamespace = \"team-a\"\n\n\
         [app.api]\nimage = \"test:v1\"\nnamespace = \"payments\"\n\n\
         [job.migrate]\nimage = \"test:v1\"\nnamespace = \"payments\"\n",
    )
    .unwrap();
    let note = super::audit::manifest_audit_note(&config);
    assert_eq!(note.app, None);
    assert_eq!(note.namespace, None);
    assert_eq!(
        note.details.get("workloads").map(String::as_str),
        Some("api@payments,migrate@payments,web@team-a")
    );
    assert_eq!(
        note.details.get("namespaces").map(String::as_str),
        Some("payments,team-a")
    );
}

#[tokio::test]
async fn delete_exec_upgrade_and_decommission_are_audited() {
    // Exec and delete on a standalone node whose agent answers both.
    let (token, plaintext) = named_user_token("alice", ApiRole::Deployer);
    let audit = audited();
    let app = answering_agent_router(vec![token], Arc::clone(&audit.events)).await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/exec/web/default",
        &plaintext,
        r#"{"command":["true"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&app, "POST", "/v1/delete/web/default", &plaintext, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for action in ["app.exec", "app.deleted"] {
        let records = audit.records(action).await;
        assert_eq!(records.len(), 1, "{action}: {records:?}");
        assert_eq!(records[0].app.as_deref(), Some("web"));
        assert_eq!(records[0].namespace.as_deref(), Some("default"));
    }
    // A refused request changed nothing, so it records nothing.
    let (status, _) = call(&app, "POST", "/v1/delete/web/default", "rbrg_wrong", "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(audit.records("app.deleted").await.len(), 1);

    // Decommission, through a council.
    let council = seeded_council("audit-decommission").await;
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        Some(Arc::clone(&audit.events)),
        Some(council.clone()),
    )
    .await;
    let body = r#"{"node_id":"worker","workloads_stopped":true,"reason":"powered off"}"#;
    let (status, reply) = call(&app, "POST", "/v1/nodes/decommission", &admin_key, body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let records = audit.records("node.decommissioned").await;
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].details.get("target_node").map(String::as_str),
        Some("worker")
    );
    assert_eq!(
        records[0].details.get("reason").map(String::as_str),
        Some("powered off")
    );
    // Cordon, drain and uncordon (#656), each naming the node.
    for (path, action) in [
        ("/v1/nodes/node-2/cordon", "node.cordoned"),
        ("/v1/nodes/node-2/drain", "node.drain_started"),
        ("/v1/nodes/node-2/uncordon", "node.uncordoned"),
    ] {
        let (status, reply) = call(&app, "POST", path, &admin_key, "").await;
        assert_eq!(status, StatusCode::OK, "{path}: {reply}");
        let records = audit.records(action).await;
        assert_eq!(records.len(), 1, "{action}");
        assert_eq!(
            records[0].details.get("target_node").map(String::as_str),
            Some("node-2"),
            "{action}"
        );
    }
    shutdown.cancel();
    council.shutdown().await.unwrap();

    // Upgrade abort, on a worker that forwards it to the leader.
    upgrade_abort_is_audited_where_it_was_asked().await;
}

/// #661 (the review of #3106): `relish os resume --skip-drain NODE` reboots
/// a node without waiting on its stalled drain, so the audit record names
/// the node. A node whose drain hasn't stalled is refused.
#[tokio::test]
async fn resuming_with_a_skipped_drain_is_audited_with_its_node() {
    use crate::os::rollout::{OsNodePhase, OsRolloutPhase};
    let council = seeded_council("audit-skip-drain").await;
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        lease_static_capabilities(),
        None,
        Some(Arc::clone(&audit.events)),
        Some(council.clone()),
    )
    .await;
    let mut rollout = crate::os::rollout::plan(
        "os-1",
        "2026.42.0",
        "https://example/os-channel.json",
        "n1",
        vec![
            ("n1".into(), "a".into(), true, "2026.41.0".into()),
            ("w1".into(), "b".into(), false, "2026.41.0".into()),
        ],
        0,
    );
    rollout.nodes[0].phase = OsNodePhase::DrainStalled {
        reason: "w1: its drain didn't finish".into(),
    };
    rollout.phase = OsRolloutPhase::Paused {
        reason: "w1: its drain didn't finish".into(),
    };
    council
        .write(crate::council::types::RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        })
        .await
        .unwrap();

    let (status, reply) = call(
        &app,
        "POST",
        "/v1/os/rollout/resume",
        &admin_key,
        r#"{"skip_drain":"n1"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "n1 hasn't stalled: {reply}");
    let (status, reply) = call(
        &app,
        "POST",
        "/v1/os/rollout/resume",
        &admin_key,
        r#"{"skip_drain":"w1"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let records = audit.records("os.rollout_resumed").await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(detail(&records[0], "skip_drain"), Some("w1"));
    let resumed = council.desired_state().await.os_rollout.unwrap();
    assert!(resumed.nodes[0].skip_drain);
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// An upgrade call a worker forwards to a leader that doesn't say it
/// recorded the call (#3143) is recorded on the worker, which is where the
/// operator's request arrived.
async fn upgrade_abort_is_audited_where_it_was_asked() {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_api = listener.local_addr().unwrap();
    let _seen = super::tests::serve_recording_leader(listener);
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
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let (commands, _receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = vec![admin];
    let audit = audited();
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
        Some(Arc::clone(&audit.events)),
    )
    .layer(axum::Extension(LeaderDirectory(directory_rx)));
    let (status, reply) = call(&app, "POST", "/v1/upgrade/abort", &admin_key, "").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let records = audit.records("upgrade.aborted").await;
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].details.get("token_name").map(String::as_str),
        Some("operator")
    );
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn fault_injected_audit_carries_namespace_and_override_flags() {
    let (token, plaintext) = named_user_token("alice", ApiRole::Deployer);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
        Some(Arc::clone(&audit.events)),
    )
    .await;
    let body = serde_json::to_string(&crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::DnsNxdomain,
        target_service: "web".to_string(),
        namespace: None,
        target_instance: None,
        target_node: None,
        duration: std::time::Duration::from_secs(30),
        injected_by: "mallory".to_string(),
        reason: Some("game day".to_string()),
        include_leader: true,
        override_safety: true,
        acknowledged: true,
    })
    .unwrap();
    let (status, reply) = call(&app, "POST", "/v1/fault", &plaintext, &body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let records = audit.records("fault.injected").await;
    assert_eq!(records.len(), 1);
    let record = &records[0];
    // The API fills in `default` for a workload fault, and the record says
    // so rather than leaving the namespace out.
    assert_eq!(record.namespace.as_deref(), Some("default"));
    assert_eq!(record.app.as_deref(), Some("web"));
    assert_eq!(
        record.details.get("override_safety").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        record.details.get("include_leader").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        record.severity,
        crate::bun::events::EventSeverity::Critical,
        "an override is recorded with extra prominence"
    );
    assert_eq!(
        record.source_address.as_deref(),
        Some(caller().to_string().as_str())
    );
    shutdown.cancel();
}

/// A DNS fault on `service` in `namespace`, which the agent applies with no
/// running instance, so a test can hold faults in several tenants at once.
fn dns_fault_in(service: &str, namespace: &str) -> String {
    serde_json::to_string(&crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::DnsNxdomain,
        target_service: service.to_string(),
        namespace: Some(namespace.to_string()),
        target_instance: None,
        target_node: None,
        duration: std::time::Duration::from_secs(300),
        injected_by: String::new(),
        reason: None,
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    })
    .unwrap()
}

/// The `service@namespace` of every fault a listing body holds, sorted.
fn fault_targets(body: &str) -> Vec<String> {
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    let faults = value.get("faults").unwrap_or(&value).clone();
    let faults: Vec<crate::smoker::types::FaultSummary> = serde_json::from_value(faults).unwrap();
    let mut targets: Vec<String> = faults
        .iter()
        .map(|fault| {
            format!(
                "{}@{}",
                fault.target_service,
                fault.namespace.as_deref().unwrap_or("-")
            )
        })
        .collect();
    targets.sort();
    targets
}

/// A router holding faults on `web` and `api` in `team-a` and on `web` in
/// `team-b`, with an admin and a Deployer scoped to `team-a` (#2844).
async fn two_tenants_with_faults() -> (
    Router,
    tokio_util::sync::CancellationToken,
    Audited,
    String,
    String,
) {
    let (admin, admin_key) = named_user_token("root", ApiRole::Admin);
    let (mut scoped, scoped_key) = named_user_token("team-a-chaos", ApiRole::Deployer);
    scoped.scope.namespaces = Some(vec!["team-a".into()]);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![admin, scoped],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
        Some(Arc::clone(&audit.events)),
    )
    .await;
    for (service, namespace) in [("web", "team-a"), ("api", "team-a"), ("web", "team-b")] {
        let body = dns_fault_in(service, namespace);
        let (status, reply) = call(&app, "POST", "/v1/fault", &admin_key, &body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    (app, shutdown, audit, admin_key, scoped_key)
}

/// A team's chaos token checks its game day left nothing behind: the
/// cluster-wide list answers it, with only its own namespace's faults.
#[tokio::test]
async fn a_scoped_token_lists_only_its_own_faults_across_the_cluster() {
    let (app, shutdown, _audit, admin_key, scoped_key) = two_tenants_with_faults().await;
    let (status, body) = call(&app, "GET", "/v1/fault?cluster=true", &scoped_key, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fault_targets(&body), vec!["api@team-a", "web@team-a"]);
    // An unscoped token still sees every tenant's faults.
    let (status, body) = call(&app, "GET", "/v1/fault?cluster=true", &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        fault_targets(&body),
        vec!["api@team-a", "web@team-a", "web@team-b"]
    );
    shutdown.cancel();
}

/// `relish agent fault list`, the `fault_list` MCP tool, run with an
/// agent's read-only token scoped to `team-a`, sees `team-a`'s faults and
/// not `team-b`'s (#2846). The filter is the API's (#2844); this holds the
/// agent command to it over real HTTP.
#[tokio::test]
async fn the_agent_fault_list_shows_a_scoped_agent_only_its_namespaces_faults() {
    let (mut agent, agent_key) = named_user_token("holmes", ApiRole::ReadOnly);
    agent.kind = crate::sesame::types::TokenKind::Agent;
    agent.scope.namespaces = Some(vec!["team-a".into()]);
    let (admin, admin_key) = named_user_token("root", ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![admin, agent],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        workload_fault_static_capabilities(),
        None,
        None,
    )
    .await;
    for (service, namespace) in [("web", "team-a"), ("api", "team-a"), ("web", "team-b")] {
        let body = dns_fault_in(service, namespace);
        let (status, reply) = call(&app, "POST", "/v1/fault", &admin_key, &body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move { serving.cancelled().await })
        .await
        .ok();
    });
    let client = crate::relish::client::BunClient::new(&url).with_token(&agent_key);
    let build = crate::relish::agent::BuildInfo {
        version: "0.4.0".to_string(),
        commit: None,
        dirty: None,
        source_digest: None,
    };
    let rendered = crate::relish::agent::fault::run_with(
        &Default::default(),
        &client,
        build,
        crate::relish::agent::DEFAULT_MAX_BYTES,
        "relish agent fault list",
    )
    .await;
    let value: serde_json::Value = serde_json::from_str(&rendered.json).unwrap();
    assert_eq!(value["ok"], true, "{value}");
    let mut targets: Vec<String> = value["data"]["faults"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fault| {
            let target = fault["target"].as_str().unwrap();
            let service = target.split(" (on ").next().unwrap();
            format!("{service}@{}", fault["namespace"].as_str().unwrap())
        })
        .collect();
    targets.sort();
    assert_eq!(targets, ["api@team-a", "web@team-a"], "{value}");
    assert_eq!(value["data"]["active"], 2);
    shutdown.cancel();
}

/// A scoped clear that names no service reverses every fault in the
/// token's scope, leaves the other tenant's alone, and is audited with the
/// ids it cleared.
#[tokio::test]
async fn a_scoped_clear_reverses_only_in_scope_faults_and_is_audited() {
    let (app, shutdown, audit, admin_key, scoped_key) = two_tenants_with_faults().await;
    let (status, body) = call(&app, "DELETE", "/v1/fault", &scoped_key, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("cleared 2 fault(s)"), "{body}");
    let (_, body) = call(&app, "GET", "/v1/fault?cluster=true", &admin_key, "").await;
    assert_eq!(fault_targets(&body), vec!["web@team-b"]);

    let records = audit.records("fault.cleared-in-scope").await;
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.details.get("count").map(String::as_str), Some("2"));
    assert_eq!(
        record.details.get("fault_ids").map(String::as_str),
        Some("1,2")
    );
    assert_eq!(
        record.details.get("token_name").map(String::as_str),
        Some("team-a-chaos")
    );
    shutdown.cancel();
}

/// `?namespace=NS` with no service clears that namespace's faults, for a
/// scoped token only inside its scope.
#[tokio::test]
async fn a_namespace_clear_stays_in_the_named_namespace_and_the_tokens_scope() {
    let (app, shutdown, audit, admin_key, scoped_key) = two_tenants_with_faults().await;
    let (status, body) = call(
        &app,
        "DELETE",
        "/v1/fault?namespace=team-b",
        &scoped_key,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("scope"), "{body}");
    let (status, body) = call(&app, "DELETE", "/v1/fault?namespace=", &scoped_key, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, body) = call(
        &app,
        "DELETE",
        "/v1/fault?namespace=team-a",
        &scoped_key,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = call(&app, "GET", "/v1/fault?cluster=true", &admin_key, "").await;
    assert_eq!(fault_targets(&body), vec!["web@team-b"]);

    // An unscoped token clears one namespace too, and nothing outside it.
    let body = dns_fault_in("web", "team-a");
    assert_eq!(
        call(&app, "POST", "/v1/fault", &admin_key, &body).await.0,
        StatusCode::OK
    );
    let (status, body) = call(&app, "DELETE", "/v1/fault?namespace=team-b", &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = call(&app, "GET", "/v1/fault?cluster=true", &admin_key, "").await;
    assert_eq!(fault_targets(&body), vec!["web@team-a"]);

    let records = audit.records("fault.cleared-in-scope").await;
    let namespaces: Vec<_> = records
        .iter()
        .map(|record| record.namespace.clone())
        .collect();
    assert_eq!(
        namespaces,
        vec![Some("team-a".to_string()), Some("team-b".to_string())]
    );
    shutdown.cancel();
}

/// An unscoped token's clear with no target still reverses every
/// workload fault, recorded as before.
#[tokio::test]
async fn an_unscoped_clear_still_reverses_every_tenants_faults() {
    let (app, shutdown, audit, admin_key, _scoped_key) = two_tenants_with_faults().await;
    let (status, body) = call(&app, "DELETE", "/v1/fault", &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = call(&app, "GET", "/v1/fault?cluster=true", &admin_key, "").await;
    assert!(fault_targets(&body).is_empty(), "{body}");
    assert_eq!(audit.records("fault.cleared-all-workload").await.len(), 1);
    assert!(audit.records("fault.cleared-in-scope").await.is_empty());
    shutdown.cancel();
}

#[tokio::test]
async fn audit_read_needs_cluster_wide_admin() {
    let (admin, admin_key) = named_user_token("root", ApiRole::Admin);
    let (mut scoped, scoped_key) = named_user_token("tenant-admin", ApiRole::Admin);
    scoped.scope.namespaces = Some(vec!["team-a".into()]);
    let (deployer, deployer_key) = named_user_token("ci", ApiRole::Deployer);
    let (reader, reader_key) = named_user_token("viewer", ApiRole::ReadOnly);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![admin, scoped, deployer, reader],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&audit.events)),
    )
    .await;
    // Something to read: the admin's own failed-free action.
    let (status, _) = call(
        &app,
        "POST",
        "/v1/apply",
        &deployer_key,
        "[app.web]\nimage = \"test:v1\"\n",
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    for (key, expected) in [
        (&scoped_key, StatusCode::FORBIDDEN),
        (&deployer_key, StatusCode::FORBIDDEN),
        (&reader_key, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(call(&app, "GET", "/v1/audit", key, "").await.0, expected);
    }
    let (status, body) = call(&app, "GET", "/v1/audit?action=app.*", &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listing: AuditListing = serde_json::from_str(&body).unwrap();
    assert_eq!(listing.records.len(), 1);
    assert_eq!(listing.records[0].action, "app.applied");
    assert!(listing.warnings.is_empty(), "{:?}", listing.warnings);
    // Reading the log is not itself a change, so it isn't audited.
    assert!(audit.records("audit.*").await.is_empty());
    shutdown.cancel();
}

#[tokio::test]
async fn service_principal_cannot_read_the_audit_log() {
    let (admin, _) = named_user_token("root", ApiRole::Admin);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![admin],
        Some("internal".into()),
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&audit.events)),
    )
    .await;
    let (status, _) = call(&app, "GET", "/v1/audit", "internal", "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&app, "GET", "/v1/audit?cluster=true", "internal", "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    shutdown.cancel();
}

#[tokio::test]
async fn a_node_without_an_audit_log_says_so() {
    let (admin, admin_key) = named_user_token("root", ApiRole::Admin);
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::new(RwLock::new(EventStore::new()))),
    )
    .await;
    let (status, body) = call(&app, "GET", "/v1/audit", &admin_key, "").await;
    assert_eq!(status, StatusCode::OK);
    let listing: AuditListing = serde_json::from_str(&body).unwrap();
    assert!(listing.records.is_empty());
    assert_eq!(listing.warnings.len(), 1);
    assert!(listing.warnings[0].contains("keeps no audit log"));
    shutdown.cancel();
}

#[tokio::test]
async fn token_creation_is_audited_without_its_plaintext() {
    let (admin, admin_key) = named_user_token("root", ApiRole::Admin);
    let council = seeded_council("audit-token-create").await;
    council
        .write(crate::council::RaftRequest::CreateApiToken(admin.clone()))
        .await
        .unwrap();
    let audit = audited();
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&audit.events)),
        Some(council.clone()),
    )
    .await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/token/create",
        &admin_key,
        r#"{"name":"ci","role":"deployer"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let plaintext = created["token"].as_str().unwrap().to_string();
    assert!(plaintext.starts_with("rbrg_"));
    let records = audit.records("token.created").await;
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].source_address.as_deref(),
        Some(caller().to_string().as_str())
    );
    let on_disk: String = std::fs::read_dir(audit.log.directory())
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(on_disk.contains("token.created"));
    assert!(!on_disk.contains(&plaintext), "the audit log holds a token");
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_broken_audit_log_does_not_fail_the_call() {
    let (token, plaintext) = named_user_token("alice", ApiRole::Deployer);
    let (events, log, _directory) = broken_audit_log().await;
    let (app, shutdown) = setup_with_auth_readiness_leases_and_events(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(events),
    )
    .await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/apply",
        &plaintext,
        "[app.web]\nimage = \"test:v1\"\n",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(log.failures(), 1);
    shutdown.cancel();
}

/// Every `POST` and `DELETE` route is audited by the layer, audits itself,
/// or is listed as unaudited with a reason. A new mutating route has to
/// choose.
#[test]
fn every_mutating_route_is_audited_or_exempt() {
    use crate::bun::authz::{Method, ROUTE_MATRIX};
    let mut unaccounted = Vec::new();
    for route in ROUTE_MATRIX
        .iter()
        .filter(|route| route.method != Method::Get)
    {
        let listed = AUDITED_ROUTES
            .iter()
            .filter(|audited| audited.method == route.method && audited.path == route.path)
            .count()
            + HANDLER_AUDITED_ROUTES
                .iter()
                .filter(|(method, path)| *method == route.method && *path == route.path)
                .count()
            + UNAUDITED_ROUTES
                .iter()
                .filter(|(method, path, _)| *method == route.method && *path == route.path)
                .count();
        if listed != 1 {
            unaccounted.push(format!(
                "{:?} {} (listed {listed} times)",
                route.method, route.path
            ));
        }
    }
    assert!(unaccounted.is_empty(), "{unaccounted:#?}");
    // And every audited route is really mounted.
    for audited in AUDITED_ROUTES {
        assert!(
            ROUTE_MATRIX
                .iter()
                .any(|route| route.method == audited.method && route.path == audited.path),
            "{} is not a mounted route",
            audited.path
        );
    }
}

/// Copying a node's logs reads the API rather than writing to it, but it
/// hands someone every tenant's logs, so it leaves the same record an export
/// does.
#[tokio::test]
async fn a_log_archive_listing_is_audited_as_an_export() {
    let audit = audited();
    let (token, key) = named_user_token("operator", ApiRole::Admin);
    let store_dir = tempfile::tempdir().unwrap();
    let store = crate::ketchup::log_store::LogStore::new(store_dir.path().to_path_buf());
    let (commands, _receiver) = mpsc::channel(1);
    let app = router(
        commands,
        None,
        Some(Arc::new(RwLock::new(store))),
        None,
        None,
        None,
        None,
        Some(Arc::new(RwLock::new(vec![token]))),
        None,
        None,
        None,
        None,
        0,
        Some(Arc::clone(&audit.events)),
    );
    let (status, body) = call(&app, "GET", "/v1/logs/archive", &key, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(audit.records("logs.exported").await.len(), 1);
}

/// A Deployer token confined to namespace `a`.
fn scoped_token(name: &str) -> (crate::sesame::types::ApiToken, String) {
    let created = crate::sesame::token::create_token(
        name,
        ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["a".to_string()]),
        },
        None,
    )
    .unwrap();
    (created.token, created.plaintext)
}

/// A standalone router with `tokens` and the durable log of `audit`.
async fn refusing_router(
    tokens: Vec<crate::sesame::types::ApiToken>,
    audit: &Audited,
) -> (Router, tokio_util::sync::CancellationToken) {
    setup_with_auth_readiness_leases_and_events(
        tokens,
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&audit.events)),
    )
    .await
}

fn detail<'a>(record: &'a AuditRecord, key: &str) -> Option<&'a str> {
    record.details.get(key).map(String::as_str)
}

#[tokio::test]
async fn a_refused_apply_is_audited_with_its_reason() {
    let (scoped, scoped_key) = scoped_token("tenant-a");
    let scoped_principal = principal_of(&scoped, &scoped_key);
    let (reader, reader_key) = named_user_token("viewer", ApiRole::ReadOnly);
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![scoped, reader], &audit).await;

    // A scoped token reaching another namespace.
    let manifest = "[app.web]\nimage = \"test:v1\"\nnamespace = \"b\"\n";
    let (status, _) = call(&app, "POST", "/v1/apply", &scoped_key, manifest).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A role that may not apply at all.
    let (status, _) = call(&app, "POST", "/v1/apply", &reader_key, manifest).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // No credential the node knows.
    let (status, _) = call(&app, "POST", "/v1/delete/web/b", "rbrg_wrong", "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Nothing happened, so nothing is recorded as done.
    assert!(audit.records("app.applied").await.is_empty());

    let records = audit.records("api.refused").await;
    assert_eq!(records.len(), 3, "{records:?}");
    let scope = &records[0];
    assert_eq!(scope.principal, scoped_principal);
    assert_eq!(detail(scope, "reason"), Some("scope"));
    assert_eq!(detail(scope, "route"), Some("POST /v1/apply"));
    assert_eq!(detail(scope, "attempted"), Some("app.applied"));
    assert_eq!(detail(scope, "token_name"), Some("tenant-a"));
    assert_eq!(scope.namespace.as_deref(), Some("b"));
    assert_eq!(
        scope.source_address.as_deref(),
        Some(caller().to_string().as_str())
    );
    assert_eq!(scope.severity, crate::bun::events::EventSeverity::Warning);

    let role = &records[1];
    assert_eq!(detail(role, "reason"), Some("forbidden"));
    assert_eq!(detail(role, "token_name"), Some("viewer"));

    let anonymous = &records[2];
    assert_eq!(anonymous.principal, "anonymous");
    assert_eq!(detail(anonymous, "reason"), Some("unauthenticated"));
    assert_eq!(
        detail(anonymous, "route"),
        Some("POST /v1/delete/{app}/{namespace}")
    );
    assert_eq!(anonymous.app.as_deref(), Some("web"));
    assert_eq!(anonymous.namespace.as_deref(), Some("b"));
    assert!(!anonymous.details.contains_key("token_name"));
    shutdown.cancel();
}

#[tokio::test]
async fn a_burst_of_refusals_is_not_stored_one_by_one() {
    let (token, _) = named_user_token("alice", ApiRole::Deployer);
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![token], &audit).await;
    for _ in 0..30 {
        let (status, _) = call(&app, "POST", "/v1/delete/web/b", "rbrg_wrong", "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let records = audit.records("api.refused").await;
    assert_eq!(
        records.len(),
        crate::bun::audit::refusals::REFUSALS_PER_WINDOW as usize
    );
    shutdown.cancel();
}

#[tokio::test]
async fn refusals_of_unaudited_routes_are_not_recorded() {
    let (token, _) = named_user_token("alice", ApiRole::Deployer);
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![token], &audit).await;
    let (status, _) = call(&app, "GET", "/v1/status", "rbrg_wrong", "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(audit.records("api.refused").await.is_empty());
    shutdown.cancel();
}

#[tokio::test]
async fn refused_requests_never_write_a_token_plaintext() {
    let (scoped, scoped_key) = scoped_token("tenant-a");
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![scoped], &audit).await;
    // A well-formed token the node doesn't know, and a real one refused by
    // its scope.
    let unknown = format!("rbrg_{}", "ab".repeat(32));
    let (status, _) = call(&app, "POST", "/v1/apply", &unknown, "[app.x]\n").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let manifest = "[app.web]\nimage = \"test:v1\"\nnamespace = \"b\"\n";
    let (status, _) = call(&app, "POST", "/v1/apply", &scoped_key, manifest).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(audit.records("api.refused").await.len(), 2);
    let on_disk: String = std::fs::read_dir(audit.log.directory())
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(on_disk.contains("api.refused"));
    for secret in [&unknown, &scoped_key] {
        assert!(
            !on_disk.contains(secret.as_str()),
            "the audit log holds a token"
        );
    }
    assert!(
        !on_disk.contains("test:v1"),
        "the audit log holds a request body"
    );
    shutdown.cancel();
}

/// A node with no Raft seat whose last copy of the leader's view is a
/// minute old: out of touch with the council (#2822).
async fn out_of_touch_council() -> Arc<crate::council::CouncilNode> {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let node = CouncilNode::new(
        9,
        CouncilConfig::default(),
        InMemoryRaftNetworkFactory::new(9, InMemoryRaftRouter::new()),
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    node.backdate_leader_view(std::time::Duration::from_secs(60));
    assert!(node.out_of_touch_for().is_some());
    Arc::new(node)
}

/// #2822: a token a node out of touch can't check gets a 503, and that
/// refusal is audited and rate-limited like a 401, so guessing tokens at a
/// cut-off node isn't a quiet way in. The record keeps how long the node
/// had been silent; the caller's answer doesn't.
#[tokio::test]
async fn an_unverifiable_token_on_a_node_out_of_touch_is_audited() {
    let (token, _) = named_user_token("alice", ApiRole::Deployer);
    let audit = audited();
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&audit.events)),
        Some(out_of_touch_council().await),
    )
    .await;
    let unknown = format!("rbrg_{}", "ab".repeat(32));

    let (status, body) = call(&app, "POST", "/v1/delete/web/b", &unknown, "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body, crate::sesame::auth::OUT_OF_TOUCH_MESSAGE);
    let records = audit.records("api.refused").await;
    assert_eq!(records.len(), 1, "{records:?}");
    let refusal = &records[0];
    assert_eq!(refusal.principal, "anonymous");
    assert_eq!(detail(refusal, "reason"), Some("unverifiable"));
    assert_eq!(
        detail(refusal, "route"),
        Some("POST /v1/delete/{app}/{namespace}")
    );
    let silence: u64 = detail(refusal, "council_silence_seconds")
        .unwrap()
        .parse()
        .unwrap();
    assert!(silence >= 60, "{silence}");

    for _ in 0..30 {
        let (status, _) = call(&app, "POST", "/v1/delete/web/b", &unknown, "").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(
        audit.records("api.refused").await.len(),
        crate::bun::audit::refusals::REFUSALS_PER_WINDOW as usize
    );
    shutdown.cancel();
}

#[test]
fn a_suppressed_refusal_summary_says_how_many_and_from_whom() {
    use crate::bun::audit::refusals::{RefusalSource, SuppressedRefusals};
    let event = super::audit::suppressed_refusals_event(
        SuppressedRefusals {
            source: RefusalSource::Caller {
                address: Some("203.0.113.9".parse().unwrap()),
                principal: "anonymous".to_string(),
                principal_kind: crate::sesame::types::PrincipalKind::Unknown,
            },
            suppressed: 45,
            window_start: 1_800_000_000,
        },
        "node-1".to_string(),
        1_800_000_060,
    );
    assert_eq!(event.action, "api.refusals_suppressed");
    assert_eq!(event.principal, "anonymous");
    assert_eq!(
        event.details.get("suppressed").map(String::as_str),
        Some("45")
    );
    assert_eq!(
        event.details.get("source").map(String::as_str),
        Some("203.0.113.9")
    );
    assert_eq!(
        event.details.get("window_start").map(String::as_str),
        Some("1800000000")
    );
    assert!(
        event.message.contains("45 more refused requests"),
        "{}",
        event.message
    );

    let overflow = super::audit::suppressed_refusals_event(
        SuppressedRefusals {
            source: RefusalSource::Overflow,
            suppressed: 7,
            window_start: 1_800_000_000,
        },
        "node-1".to_string(),
        1_800_000_060,
    );
    assert_eq!(overflow.principal, "*");
    assert!(
        overflow.message.contains("other sources"),
        "{}",
        overflow.message
    );
}

/// A boot log change is audited with where the node now sends its kernel
/// log, or `off` (#2149).
#[tokio::test]
async fn a_boot_log_change_is_audited_with_its_target() {
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![admin], &audit).await;
    let esp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(esp.path().join("boot/EFI")).unwrap();
    let app = app.layer(axum::Extension(crate::os::netlog::NetlogPaths {
        esp_candidates: vec![esp.path().join("boot")],
        netconsole: esp.path().join("netconsole"),
        restart: vec!["true".into()],
        journal: vec!["true".into()],
    }));

    for body in [r#"{"target":"10.42.0.1"}"#, r#"{"target":null}"#] {
        let (status, reply) = call(&app, "POST", "/v1/os/boot-logs", &admin_key, body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    let records = audit.records("os.boot_logs_set").await;
    let targets: Vec<Option<&str>> = records.iter().map(|r| detail(r, "target")).collect();
    assert_eq!(targets, vec![Some("10.42.0.1:6666"), Some("off")]);

    // A body that doesn't say what it wants changes nothing.
    let (status, _) = call(&app, "POST", "/v1/os/boot-logs", &admin_key, "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(audit.records("os.boot_logs_set").await.len(), 2);
    shutdown.cancel();
}

/// A standalone router whose agent sets `manager`'s upgrade marker aside
/// when asked, as the real loop does.
async fn marker_router(
    tokens: Vec<crate::sesame::types::ApiToken>,
    events: Arc<RwLock<EventStore>>,
    manager: crate::upgrade::manager::UpgradeManager,
) -> Router {
    let (commands, mut receiver) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(command) = receiver.recv().await {
            if let AgentCommand::UpgradeMarkerSetAside { response } = command {
                let moved = manager.set_marker_aside().await;
                let _ = response.send(moved.map_err(crate::bun::BunError::Upgrade));
            }
        }
    });
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    router(
        commands,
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
        Some(events),
    )
}

/// #3491: an admin sets a marker Bun can't read aside through the API, the
/// only way there is on an appliance. The answer and the audit record say
/// what moved, where to and why; a deployer is refused and moves nothing;
/// and once the marker is gone there is nothing to set aside.
#[tokio::test]
async fn setting_an_unreadable_upgrade_marker_aside_is_audited_with_what_moved() {
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let (deployer, deployer_key) = named_user_token("ci", ApiRole::Deployer);
    let audit = audited();
    let data = tempfile::tempdir().unwrap();
    let binaries = tempfile::tempdir().unwrap();
    let manager = crate::upgrade::manager::UpgradeManager::new(
        &crate::config::node::UpgradeSection {
            binary_dir: Some(binaries.path().to_path_buf()),
            ..Default::default()
        },
        data.path(),
        &binaries.path().join("bun"),
        "0.1.0".parse().unwrap(),
        vec!["bun".to_string()],
    )
    .unwrap();
    let marker = crate::upgrade::marker::UpgradeMarker::path_in(data.path());
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    let bytes = br#"{"schema":2,"phase":"Draining"}"#;
    std::fs::write(&marker, bytes).unwrap();
    let app = marker_router(vec![admin, deployer], Arc::clone(&audit.events), manager).await;
    let route = "/v1/upgrade/marker/set-aside";

    let (status, _) = call(&app, "POST", route, &deployer_key, "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read(&marker).unwrap(), bytes);
    assert!(audit.records("upgrade.marker_set_aside").await.is_empty());

    let (status, reply) = call(&app, "POST", route, &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let answer: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(answer["outcome"], "moved");
    let moved: crate::schema_floor::SetAside = serde_json::from_str(&reply).unwrap();
    assert_eq!(moved.file, marker.display().to_string());
    assert!(
        moved
            .reason
            .starts_with("schema 2 (this Bun reads schema 1): "),
        "{}",
        moved.reason
    );
    assert!(!marker.exists());
    assert_eq!(std::fs::read(&moved.moved_to).unwrap(), bytes);

    let records = audit.records("upgrade.marker_set_aside").await;
    assert_eq!(records.len(), 1, "{records:?}");
    for (key, value) in [
        ("file", moved.file.as_str()),
        ("moved_to", moved.moved_to.as_str()),
        ("reason", moved.reason.as_str()),
        ("token_name", "operator"),
    ] {
        assert_eq!(detail(&records[0], key), Some(value), "{key}: {records:?}");
    }
    assert_eq!(
        records[0].message,
        format!(
            "upgrade.marker_set_aside by operator ({} moved to {})",
            moved.file, moved.moved_to
        )
    );

    // Nothing left to set aside: refused, and not recorded as done.
    let (status, reply) = call(&app, "POST", route, &admin_key, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert!(reply.contains("there is no upgrade marker at "), "{reply}");
    assert_eq!(audit.records("upgrade.marker_set_aside").await.len(), 1);
}

/// #3492: the same for an appliance's saved OS update state. Afterwards
/// the node reports idle, and a second request finds nothing to move.
#[tokio::test]
async fn setting_an_unreadable_os_update_state_aside_is_audited_with_what_moved() {
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let (reader, reader_key) = named_user_token("viewer", ApiRole::ReadOnly);
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![admin, reader], &audit).await;
    let route = "/v1/os/state/set-aside";

    // Not an appliance: there is no slot, and nothing to move.
    let (status, reply) = call(&app, "POST", route, &admin_key, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert!(reply.contains("isn't an appliance"), "{reply}");

    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("os-update.json");
    let bytes = br#"{"state":"rebooting","target":"2026.42.0"}"#;
    std::fs::write(&state_file, bytes).unwrap();
    let slot = crate::os::slot::OsSlot::new(
        crate::os::slot::SlotPaths {
            state_file: state_file.clone(),
            boot_count: dir.path().join("LoaderBootCountPath"),
            ..Default::default()
        },
        "x86_64",
        Vec::new(),
        Some("2026.41.0".into()),
    );
    let app = app.layer(axum::Extension(Arc::clone(&slot)));

    let (status, _) = call(&app, "POST", route, &reader_key, "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read(&state_file).unwrap(), bytes);

    let (status, reply) = call(&app, "POST", route, &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let answer: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(answer["outcome"], "moved");
    let moved: crate::schema_floor::SetAside = serde_json::from_str(&reply).unwrap();
    assert_eq!(moved.file, state_file.display().to_string());
    assert_eq!(moved.reason, "no schema number (this Bun reads schema 1)");
    assert!(!state_file.exists());
    assert_eq!(std::fs::read(&moved.moved_to).unwrap(), bytes);
    assert_eq!(slot.state().await, crate::os::rollout::OsUpdateState::Idle);

    let records = audit.records("os.state_set_aside").await;
    assert_eq!(records.len(), 1, "{records:?}");
    for (key, value) in [
        ("file", moved.file.as_str()),
        ("moved_to", moved.moved_to.as_str()),
        ("reason", moved.reason.as_str()),
    ] {
        assert_eq!(detail(&records[0], key), Some(value), "{key}: {records:?}");
    }
    assert_eq!(
        records[0].message,
        format!(
            "os.state_set_aside by operator ({} moved to {})",
            moved.file, moved.moved_to
        )
    );

    let (status, reply) = call(&app, "POST", route, &admin_key, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert!(
        reply.contains("can be read (it is idle), so there is nothing to set aside"),
        "{reply}"
    );
    assert_eq!(audit.records("os.state_set_aside").await.len(), 1);
    shutdown.cancel();
}

/// #3492: a saved state that couldn't be read when Bun started and reads
/// now is judged in place, and nothing is moved. The slot changed, so the
/// request is audited, under its own action and never as a set-aside.
#[tokio::test]
async fn a_saved_os_update_state_that_reads_again_is_judged_not_moved_and_audited() {
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![admin], &audit).await;
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("os-update.json");
    std::fs::write(&state_file, b"\0\0\0").unwrap();
    let slot = crate::os::slot::OsSlot::new(
        crate::os::slot::SlotPaths {
            state_file: state_file.clone(),
            boot_count: dir.path().join("LoaderBootCountPath"),
            ..Default::default()
        },
        "x86_64",
        Vec::new(),
        Some("2026.41.0".into()),
    );
    std::fs::write(
        &state_file,
        br#"{"schema":1,"state":"rebooting","target":"2026.42.0"}"#,
    )
    .unwrap();
    let app = app.layer(axum::Extension(Arc::clone(&slot)));
    let route = "/v1/os/state/set-aside";
    let file = state_file.display().to_string();

    // The request did what was wanted (the node no longer reports
    // `unreadable`), so it succeeds, and says that nothing was moved.
    let (status, reply) = call(&app, "POST", route, &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reply).unwrap(),
        serde_json::json!({
            "outcome": "reread",
            "file": file,
            "moved_to": null,
            "reason": null,
            "state": "failed",
        })
    );
    // A reader that only knows a move can't take this for one.
    assert!(serde_json::from_str::<crate::schema_floor::SetAside>(&reply).is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(audit.records("os.state_set_aside").await.is_empty());
    let records = audit.records("os.state_reread").await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(detail(&records[0], "file"), Some(file.as_str()));
    assert_eq!(detail(&records[0], "state"), Some("failed"));
    assert_eq!(detail(&records[0], "token_name"), Some("operator"));
    assert_eq!(
        records[0].message,
        format!(
            "os.state_reread by operator ({file} can be read now, and nothing was moved; this \
             node reports failed)"
        )
    );

    // The second request changes nothing, and records nothing.
    let (status, reply) = call(&app, "POST", route, &admin_key, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert!(reply.contains("can be read (it is failed)"), "{reply}");
    assert_eq!(audit.records("os.state_reread").await.len(), 1);
    shutdown.cancel();
}

/// A re-read leaves exactly one audit record, whatever its action: the
/// handler's `os.state_reread`. The route's own `os.state_set_aside` would
/// be a second one, for a move that didn't happen.
#[tokio::test]
async fn a_reread_leaves_exactly_one_audit_record() {
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let audit = audited();
    let (app, shutdown) = refusing_router(vec![admin], &audit).await;
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("os-update.json");
    std::fs::write(&state_file, b"\0\0\0").unwrap();
    let slot = crate::os::slot::OsSlot::new(
        crate::os::slot::SlotPaths {
            state_file: state_file.clone(),
            boot_count: dir.path().join("LoaderBootCountPath"),
            ..Default::default()
        },
        "x86_64",
        Vec::new(),
        Some("2026.41.0".into()),
    );
    std::fs::write(
        &state_file,
        br#"{"schema":1,"state":"rebooting","target":"2026.42.0"}"#,
    )
    .unwrap();
    let app = app.layer(axum::Extension(slot));
    let before = audit.log.query(AuditFilter::default()).await.unwrap();
    assert!(before.is_empty(), "{before:?}");

    let (status, reply) = call(&app, "POST", "/v1/os/state/set-aside", &admin_key, "").await;
    assert_eq!(status, StatusCode::OK, "{reply}");

    let records = audit.log.query(AuditFilter::default()).await.unwrap();
    let actions: Vec<&str> = records.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, vec!["os.state_reread"], "{records:?}");
    shutdown.cancel();
}

/// A standalone router whose agent says no app is deployed and removes any
/// volume it's asked to, reporting 4,096 bytes freed.
async fn volume_removing_router(
    tokens: Vec<crate::sesame::types::ApiToken>,
    events: Arc<RwLock<EventStore>>,
) -> Router {
    let (commands, mut receiver) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(command) = receiver.recv().await {
            match command {
                AgentCommand::DesiredApps { response } => {
                    let _ = response.send(Vec::new());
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
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    router(
        commands,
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
        Some(events),
    )
}

/// #2121: who removed which volume, from which node, and when.
#[tokio::test]
async fn removing_a_volume_records_who_removed_what_where_and_when() {
    let (token, plaintext) = named_user_token("alice", ApiRole::Deployer);
    let principal = principal_of(&token, &plaintext);
    let audit = audited();
    let app = volume_removing_router(vec![token], Arc::clone(&audit.events)).await;
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let (status, body) = call(
        &app,
        "DELETE",
        "/v1/volumes/prod/web?path=/data",
        &plaintext,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let removal: crate::bun::volume_retirement::VolumeRemoval =
        serde_json::from_str(&body).unwrap();
    assert_eq!(removal.path, "/data");
    assert_eq!(removal.freed_bytes, 4096);

    let records = audit.records("volume.removed").await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record.principal, principal);
    assert_eq!(record.namespace.as_deref(), Some("prod"));
    assert_eq!(record.app.as_deref(), Some("web"));
    assert!(record.timestamp >= before, "{record:?}");
    for (key, value) in [
        ("volume", "/data"),
        ("node", removal.node.as_str()),
        ("backend", "plain"),
        ("freed_bytes", "4096"),
        ("token_name", "alice"),
    ] {
        assert_eq!(
            record.details.get(key).map(String::as_str),
            Some(value),
            "{key}: {record:?}"
        );
    }
}

/// #2121: a refused removal records nothing as removed, and a read-only
/// token's attempt is recorded as a refusal.
#[tokio::test]
async fn a_refused_volume_removal_is_not_recorded_as_a_removal() {
    let (reader, reader_key) = named_user_token("bob", ApiRole::ReadOnly);
    let audit = audited();
    let app = volume_removing_router(vec![reader], Arc::clone(&audit.events)).await;

    let (status, _) = call(
        &app,
        "DELETE",
        "/v1/volumes/prod/web?path=/data",
        &reader_key,
        "",
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(audit.records("volume.removed").await.is_empty());
    let refused = audit.records("api.refused").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(
        refused[0].details.get("attempted").map(String::as_str),
        Some("volume.removed")
    );
}

/// A TLS identity for `node`, signed by the seeded cluster's own Node CA,
/// so a node serving or calling with it is one the cluster trusts.
fn cluster_node_identity(
    init: &crate::sesame::init::InitResult,
    node: &str,
    serial: u64,
) -> crate::sesame::identity_store::NodeIdentity {
    use crate::sesame::types::{CaRole, SerialNumber};

    let state = &init.security_state;
    let node_ca = state.active_ca(CaRole::Node).unwrap();
    let root_ca = state.active_ca(CaRole::Root).unwrap();
    let (keypair, params) =
        crate::sesame::ca::ca_signing_material(node_ca, &init.master_secret).unwrap();
    let (certificate_der, private_key_der, serial) =
        crate::sesame::ca::issue_node_cert(node, SerialNumber(serial), &keypair, &params).unwrap();
    crate::sesame::identity_store::NodeIdentity {
        node_id: node.to_string(),
        certificate_der,
        private_key_der,
        serial,
        ca_generation: node_ca.generation,
        node_ca_der: node_ca.certificate_der.clone(),
        root_ca_der: root_ca.certificate_der.clone(),
        trust: crate::sesame::trust::TrustSet::from_state(state).unwrap(),
        not_before: std::time::SystemTime::UNIX_EPOCH,
        not_after: std::time::SystemTime::UNIX_EPOCH,
    }
}

/// A follower: its router, its council, which isn't the leader, and the
/// channel ends its router needs kept open.
struct Follower {
    app: Router,
    council: Arc<crate::council::CouncilNode>,
    _directory: tokio::sync::watch::Sender<crate::mustard::directory::NodeDirectory>,
    _commands: mpsc::Receiver<AgentCommand>,
}

/// A follower whose gossip directory and membership table name the leader,
/// `node-1`, at `leader_api`, and which reaches it with `cluster_http`.
/// `council` is the follower's council; `None` gives it one of its own that
/// never elects, so it forwards every write.
async fn follower_router(
    tokens: Vec<crate::sesame::types::ApiToken>,
    events: Arc<RwLock<EventStore>>,
    leader_api: std::net::SocketAddr,
    cluster_http: crate::cluster::ClusterHttp,
    council: Option<Arc<crate::council::CouncilNode>>,
) -> Follower {
    use crate::council::CouncilNode;
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let council = match council {
        Some(council) => council,
        None => Arc::new(
            CouncilNode::new(
                2,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(2, InMemoryRaftRouter::new()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        ),
    };
    let membership = Arc::new(RwLock::new(vec![NodeMembershipInfo {
        node_id: crate::meat::NodeId::new("node-1"),
        address: leader_api,
        api_advertised: true,
        jobs: None,
    }]));
    let (directory_tx, directory_rx) =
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
    let (commands, receiver) = mpsc::channel(4);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    let app = router_with_upgrade(
        commands,
        None,
        None,
        None,
        None,
        None,
        Some(council.clone()),
        Some(store),
        Some("internal".into()),
        None,
        Some(membership),
        None,
        None,
        9117,
        Some(events),
        None,
        None,
        "default".to_string(),
        Some("node-2".to_string()),
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        cluster_http,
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
    )
    .layer(axum::Extension(LeaderDirectory(directory_rx)));
    Follower {
        app,
        council,
        _directory: directory_tx,
        _commands: receiver,
    }
}

/// A leader serving its API over node mTLS, and a follower that reaches it
/// with its own node certificate, both from one seeded cluster (#3143).
struct ForwardingPair {
    follower: Follower,
    follower_audit: Audited,
    admin: crate::sesame::types::ApiToken,
    admin_key: String,
    leader_api: std::net::SocketAddr,
    leader_trust: crate::sesame::trust::TrustSet,
    councils: Vec<Arc<crate::council::CouncilNode>>,
    stop: tokio_util::sync::CancellationToken,
    leader_shutdown: tokio_util::sync::CancellationToken,
}

impl ForwardingPair {
    /// Start the pair on a seeded one-node council; the follower finds the
    /// leader through its gossip directory. `leader_events` is the leader's
    /// event store: `None` for a leader with no audit log at all.
    async fn start(tag: &str, leader_events: Option<Arc<RwLock<EventStore>>>) -> Self {
        let (council, _log, init) = seeded_council_with_init(tag).await;
        Self::launch(init, council, None, leader_events).await
    }

    /// Start the pair on one two-voter council, led by node 1, so the
    /// follower is a real Raft follower that finds the leader through Raft
    /// and its membership table, as `cluster_apply` does.
    async fn start_clustered(leader_events: Option<Arc<RwLock<EventStore>>>) -> Self {
        let councils = council_of(2).await;
        let init = crate::sesame::init::initialize_cluster("apitest", "node-1").unwrap();
        Self::launch(
            init,
            councils[0].clone(),
            Some(councils[1].clone()),
            leader_events,
        )
        .await
    }

    async fn launch(
        init: crate::sesame::init::InitResult,
        council: Arc<crate::council::CouncilNode>,
        follower_council: Option<Arc<crate::council::CouncilNode>>,
        leader_events: Option<Arc<RwLock<EventStore>>>,
    ) -> Self {
        let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
        let (leader_app, leader_shutdown) = setup_with_auth_leases_events_and_council(
            vec![admin.clone()],
            Some("internal".into()),
            crate::bun::readiness::ReadinessTracker::new(),
            lease_static_capabilities(),
            None,
            leader_events,
            Some(council.clone()),
        )
        .await;
        // The leader serves its API over TLS, as a clustered node does.
        let leader_identity = cluster_node_identity(&init, "node-1", 901);
        let config = crate::sesame::mtls::build_api_server_config(
            &leader_identity,
            crate::sesame::mtls::CrlHandle::default(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leader_api = listener.local_addr().unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        tokio::spawn(crate::sesame::connection::serve_router_over_tls(
            listener,
            tokio_rustls::TlsAcceptor::from(config),
            leader_app,
            crate::sesame::connection::ConnectionTimeouts::PRODUCTION,
            stop.clone(),
        ));
        // The follower reaches it with its own node certificate.
        let follower_identity = cluster_node_identity(&init, "node-2", 902);
        let cluster_http = crate::cluster::ClusterHttp::secure(
            crate::sesame::mtls::build_cluster_http_client(
                &follower_identity,
                crate::sesame::mtls::CrlHandle::default(),
            )
            .unwrap(),
        );
        let follower_audit = audited();
        let follower = follower_router(
            vec![admin.clone()],
            Arc::clone(&follower_audit.events),
            leader_api,
            cluster_http,
            follower_council,
        )
        .await;
        let mut councils = vec![council];
        if !councils
            .iter()
            .any(|known| Arc::ptr_eq(known, &follower.council))
        {
            councils.push(follower.council.clone());
        }
        ForwardingPair {
            follower,
            follower_audit,
            admin,
            admin_key,
            leader_api,
            leader_trust: leader_identity.trust,
            councils,
            stop,
            leader_shutdown,
        }
    }

    async fn stop(self) {
        self.stop.cancel();
        self.leader_shutdown.cancel();
        for council in self.councils {
            council.shutdown().await.unwrap();
        }
    }
}

/// An event store whose audit log fails every write from now on: one record
/// per segment, and no directory left to make the next segment in.
async fn broken_audit_log() -> (Arc<RwLock<EventStore>>, AuditLog, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("audit");
    let log = AuditLog::open(
        path.clone(),
        AuditLimits {
            max_total_bytes: 1 << 20,
            segment_bytes: 1,
        },
    )
    .unwrap();
    assert!(
        log.submit(crate::bun::events::AuditEvent {
            timestamp: 1,
            kind: crate::bun::events::EventKind::Operation,
            severity: crate::bun::events::EventSeverity::Info,
            action: "app.applied".to_string(),
            principal: "token:alice".to_string(),
            principal_kind: crate::sesame::types::PrincipalKind::Human,
            app: None,
            namespace: None,
            node: None,
            source_address: None,
            details: Default::default(),
            message: String::new(),
        })
        .written()
        .await
    );
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::write(&path, b"not a directory").unwrap();
    let mut store = EventStore::new();
    store.set_audit_log(log.clone());
    (Arc::new(RwLock::new(store)), log, directory)
}

/// #3143: an audited call a follower forwards to the leader over node mTLS
/// is in the trail once, on the leader, as the person who asked, naming
/// both nodes and the client's own address. Before the fix the follower
/// recorded it too, so `relish audit` showed every such action twice. The
/// cordon goes through `forward_upgrade_to_leader`.
#[tokio::test]
async fn a_forwarded_call_is_recorded_once_by_the_leader_naming_both_nodes() {
    let leader_audit = audited();
    let pair =
        ForwardingPair::start("audit-forwarded", Some(Arc::clone(&leader_audit.events))).await;
    let principal = principal_of(&pair.admin, &pair.admin_key);

    for (path, action) in [
        ("/v1/nodes/node-3/cordon", "node.cordoned"),
        ("/v1/nodes/node-3/uncordon", "node.uncordoned"),
    ] {
        let (status, reply) = call(&pair.follower.app, "POST", path, &pair.admin_key, "").await;
        assert_eq!(status, StatusCode::OK, "{path}: {reply}");
        assert!(
            pair.follower_audit.records(action).await.is_empty(),
            "the follower recorded {action} as well as the leader"
        );
        let records = leader_audit.records(action).await;
        assert_eq!(records.len(), 1, "{action}: {records:?}");
        let record = &records[0];
        assert_eq!(record.principal, principal);
        assert_eq!(detail(record, "token_name"), Some("operator"));
        assert_eq!(detail(record, "forwarded_from"), Some("node-2"));
        assert_eq!(detail(record, "forwarded_to"), Some("node-1"));
        assert_eq!(record.node.as_deref(), Some("node-1"));
        assert_eq!(
            record.source_address.as_deref(),
            Some(caller().to_string().as_str()),
            "the record names the client, not the follower"
        );
        assert!(record.message.contains("forwarded by node-2"), "{record:?}");
    }

    // A client that sends the forwarding headers straight to the leader,
    // with no node certificate, is recorded as itself, and isn't told
    // anything was recorded for a node.
    let anonymous = crate::sesame::mtls::build_ca_pinned_client(pair.leader_trust.clone())
        .unwrap()
        .post(format!(
            "https://{}/v1/nodes/node-4/cordon",
            pair.leader_api
        ))
        .bearer_auth(&pair.admin_key)
        .header(super::LEADER_FORWARDED_HEADER, "1")
        .header(super::FORWARDED_CLIENT_HEADER, "198.51.100.7:1")
        .header(super::FORWARDED_FOR_USER_HEADER, "1")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status().as_u16(), 200);
    assert!(
        !anonymous
            .headers()
            .contains_key(super::LEADER_AUDITED_HEADER)
    );
    let records = leader_audit.records("node.cordoned").await;
    let forged: Vec<_> = records
        .iter()
        .filter(|record| detail(record, "target_node") == Some("node-4"))
        .collect();
    assert_eq!(forged.len(), 1, "{records:?}");
    assert_eq!(detail(forged[0], "forwarded_from"), None);
    let source = forged[0].source_address.as_deref().unwrap_or_default();
    assert!(source.starts_with("127.0.0.1:"), "{source}");

    pair.stop().await;
}

/// #3143 review: a forwarded apply, whose answer the follower streams back
/// from the leader, is recorded once, on the leader.
#[tokio::test]
async fn a_forwarded_streamed_apply_is_recorded_once_by_the_leader() {
    let leader_audit = audited();
    let pair = ForwardingPair::start_clustered(Some(Arc::clone(&leader_audit.events))).await;
    let manifest = "[namespace.forwarded]\nmax_apps = 1\n";
    let (status, reply) = call(
        &pair.follower.app,
        "POST",
        "/v1/apply",
        &pair.admin_key,
        manifest,
    )
    .await;
    assert!(status.is_success(), "{status}: {reply}");
    assert!(
        pair.follower_audit.records("app.applied").await.is_empty(),
        "the follower recorded the apply as well as the leader"
    );
    let records = leader_audit.records("app.applied").await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(detail(&records[0], "forwarded_from"), Some("node-2"));
    assert_eq!(detail(&records[0], "token_name"), Some("operator"));
    pair.stop().await;
}

/// #3143 review: a leader that can't record a forwarded call (no audit log,
/// or a log whose write fails) sends no confirmation, so the follower
/// records the call itself and the action is never lost.
#[tokio::test]
async fn a_leader_that_cannot_record_leaves_the_record_to_the_follower() {
    let pair = ForwardingPair::start("audit-forwarded-no-log", None).await;
    let (status, reply) = call(
        &pair.follower.app,
        "POST",
        "/v1/nodes/node-3/cordon",
        &pair.admin_key,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let records = pair.follower_audit.records("node.cordoned").await;
    assert_eq!(records.len(), 1, "no log on the leader: {records:?}");
    pair.stop().await;

    let (events, log, _directory) = broken_audit_log().await;
    let pair = ForwardingPair::start("audit-forwarded-broken-log", Some(events)).await;
    let (status, reply) = call(
        &pair.follower.app,
        "POST",
        "/v1/nodes/node-3/cordon",
        &pair.admin_key,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(log.failures() >= 1, "the leader's write should have failed");
    let records = pair.follower_audit.records("node.cordoned").await;
    assert_eq!(
        records.len(),
        1,
        "a failed write on the leader: {records:?}"
    );
    pair.stop().await;
}

/// #3143 review: on a plaintext cluster the leader can never prove who
/// forwarded a call, so it never confirms one. A follower that reaches the
/// leader in plaintext ignores a confirmation and records the call: here
/// whatever answers sends one anyway.
#[tokio::test]
async fn a_plaintext_follower_ignores_a_confirmation_and_records() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader_api = listener.local_addr().unwrap();
    let leader = axum::Router::new().fallback(|| async {
        (
            StatusCode::OK,
            [(super::LEADER_AUDITED_HEADER, "node-1")],
            Json(serde_json::json!({ "status": "cordoned" })),
        )
    });
    tokio::spawn(async move { axum::serve(listener, leader).await.unwrap() });
    let (admin, admin_key) = named_user_token("operator", ApiRole::Admin);
    let audit = audited();
    let follower = follower_router(
        vec![admin],
        Arc::clone(&audit.events),
        leader_api,
        crate::cluster::ClusterHttp::plaintext(),
        None,
    )
    .await;
    let (status, reply) = call(
        &follower.app,
        "POST",
        "/v1/nodes/node-3/cordon",
        &admin_key,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(audit.records("node.cordoned").await.len(), 1);
    follower.council.shutdown().await.unwrap();
}

/// #3143 review: only the audit layer's own confirmation reaches the
/// follower. A handler's answer that already carries the header (a relay
/// that passed an upstream's headers on) loses it, and a request the leader
/// couldn't record, or wasn't proven forwarded, gets none.
#[test]
fn only_the_audit_layer_confirms_a_forwarded_record() {
    use super::audit::settle_forwarded_confirmation;
    let forwarded = crate::bun::audit::RequestOrigin {
        caller: None,
        forwarded_by: Some("node-2".to_string()),
    };
    let direct = crate::bun::audit::RequestOrigin::default();
    let answer = || {
        let mut response = StatusCode::OK.into_response();
        response.headers_mut().insert(
            super::LEADER_AUDITED_HEADER,
            axum::http::HeaderValue::from_static("someone-else"),
        );
        response
    };
    let header = |response: &Response| {
        response
            .headers()
            .get(super::LEADER_AUDITED_HEADER)
            .map(|value| value.to_str().unwrap().to_string())
    };

    let mut unrecorded = answer();
    settle_forwarded_confirmation(&mut unrecorded, &forwarded, false, "node-1");
    assert_eq!(header(&unrecorded), None);

    let mut not_proven = answer();
    settle_forwarded_confirmation(&mut not_proven, &direct, true, "node-1");
    assert_eq!(header(&not_proven), None);

    let mut confirmed = answer();
    settle_forwarded_confirmation(&mut confirmed, &forwarded, true, "node-1");
    assert_eq!(header(&confirmed).as_deref(), Some("node-1"));
}

/// #3143: headers a client sets can neither hide an audited call nor change
/// its record. Without a node's TLS certificate the forwarding headers are
/// ignored, and the leader's "recorded" answer means nothing on a request.
#[tokio::test]
async fn client_set_forwarding_headers_neither_hide_nor_alter_the_record() {
    let (token, plaintext) = named_user_token("alice", ApiRole::Deployer);
    let principal = principal_of(&token, &plaintext);
    let audit = audited();
    let app = answering_agent_router(vec![token], Arc::clone(&audit.events)).await;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/delete/web/default")
        .header("authorization", format!("Bearer {plaintext}"))
        .header(super::LEADER_FORWARDED_HEADER, "1")
        .header(super::FORWARDED_CLIENT_HEADER, "198.51.100.7:1")
        .header(super::FORWARDED_FOR_USER_HEADER, "1")
        .header(super::LEADER_AUDITED_HEADER, "node-1")
        .extension(axum::extract::ConnectInfo(caller()))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        !response
            .headers()
            .contains_key(super::LEADER_AUDITED_HEADER)
    );
    let records = audit.records("app.deleted").await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record.principal, principal);
    assert_eq!(detail(record, "token_name"), Some("alice"));
    assert_eq!(detail(record, "forwarded_from"), None);
    assert_eq!(detail(record, "forwarded_to"), None);
    assert_eq!(
        record.source_address.as_deref(),
        Some(caller().to_string().as_str())
    );
}
