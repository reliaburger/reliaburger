//! Route-level tests for the cluster-wide views (F07, #365).
//!
//! Each view is served by one real router whose membership names a fake
//! peer: a small axum app on an ephemeral port that answers the way another
//! node would. The tests check the merge (every node's rows, tagged with
//! their node), partial failure (a member that doesn't answer is a warning,
//! not an error or a silent gap), that peers are asked with `local=true` so
//! they never fan out again, and that the caller's namespace scope trims the
//! merged rows.

use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::extract::Query;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::*;
use crate::bun::cluster_view::{ClusterDeployHistory, ClusterEvents};
use crate::bun::events::{EventKind, EventSeverity, EventStore};
use crate::meat::deploy_types::{DeployId, DeployResult};
use crate::meat::types::AppId;

type Params = Query<std::collections::HashMap<String, String>>;

/// Serve `peer` on an ephemeral port and return its address.
async fn serve_peer(peer: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, peer).await.unwrap();
    });
    address
}

/// An address nothing listens on, so a request to it fails fast (#1844).
fn dead_address() -> SocketAddr {
    crate::refused_address::refused_address()
}

fn members(nodes: &[(&str, SocketAddr)]) -> Arc<RwLock<Vec<NodeMembershipInfo>>> {
    Arc::new(RwLock::new(
        nodes
            .iter()
            .map(|(name, address)| NodeMembershipInfo {
                node_id: crate::meat::NodeId::new(*name),
                address: *address,
                api_advertised: true,
                jobs: None,
            })
            .collect(),
    ))
}

/// Refuse a fan-out request that would make the peer fan out in turn.
fn require_local(params: &std::collections::HashMap<String, String>) -> Result<(), StatusCode> {
    match params.get("local").map(String::as_str) {
        Some("true") => Ok(()),
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

fn history_entry(app: &str, namespace: &str, id: u64, created_secs: u64) -> DeployHistoryEntry {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(created_secs);
    DeployHistoryEntry {
        id: DeployId(id),
        app_id: AppId::new(app, namespace),
        image: format!("{app}:{id}"),
        result: DeployResult::Completed,
        created_at: at,
        completed_at: at,
        steps_completed: 1,
        steps_total: 1,
        spec: None,
    }
}

/// A stand-in agent loop: answers status and follow requests.
fn spawn_agent(
    statuses: Vec<InstanceStatus>,
    follow_lines: Vec<String>,
) -> mpsc::Sender<AgentCommand> {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(command) = cmd_rx.recv().await {
            match command {
                AgentCommand::Status { response } => {
                    let _ = response.send(statuses.clone());
                }
                AgentCommand::ResolveExecutionLogs {
                    app_name,
                    namespace,
                    instance,
                    response,
                } => {
                    let _ = response.send(Ok(crate::bun::agent::LogExecutionSelection {
                        logical_name: app_name.clone(),
                        instances: statuses
                            .iter()
                            .filter(|status| {
                                status.app_name == app_name && status.namespace == namespace
                            })
                            .map(|status| status.id.clone())
                            .collect(),
                        selected_instance: instance,
                    }));
                }
                AgentCommand::FollowLogs { lines, .. } => {
                    let follow_lines = follow_lines.clone();
                    tokio::spawn(async move {
                        for line in follow_lines {
                            if lines.send(line).await.is_err() {
                                return;
                            }
                        }
                        // Hold the stream open like a running replica.
                        lines.closed().await;
                    });
                }
                _ => {}
            }
        }
    });
    cmd_tx
}

struct Setup {
    cmd_tx: mpsc::Sender<AgentCommand>,
    history: Vec<DeployHistoryEntry>,
    events: Option<Arc<RwLock<EventStore>>>,
    members: Option<Arc<RwLock<Vec<NodeMembershipInfo>>>>,
    tokens: Vec<crate::sesame::types::ApiToken>,
    council: Option<Arc<crate::council::CouncilNode>>,
    service_token: Option<String>,
    spec_redaction: crate::bun::spec_read::SpecRedaction,
    /// This node's gossip name; a cluster-wide log follow needs one.
    node_name: Option<String>,
    /// The remembered-member table `bun` layers onto its router.
    known: Option<KnownMembers>,
}

impl Setup {
    fn new(cmd_tx: mpsc::Sender<AgentCommand>) -> Self {
        Self {
            cmd_tx,
            history: Vec::new(),
            events: None,
            members: None,
            tokens: Vec::new(),
            council: None,
            service_token: None,
            spec_redaction: crate::bun::spec_read::SpecRedaction::Secrets,
            node_name: None,
            known: None,
        }
    }

    async fn router(self) -> Router {
        let token_store = if self.tokens.is_empty() {
            None
        } else {
            let store = crate::sesame::auth::new_token_store();
            *store.write().await = self.tokens;
            Some(store)
        };
        let router = router_with_upgrade(
            self.cmd_tx,
            None,
            None,
            Some(Arc::new(RwLock::new(self.history.into_iter().collect()))),
            None,
            None,
            self.council,
            token_store,
            self.service_token,
            None,
            self.members,
            None,
            None,
            9117,
            self.events,
            None,
            None,
            "default".to_string(),
            self.node_name,
            crate::bun::build_runner::BuildSettings::with_timeout(900),
            crate::cluster::ClusterHttp::plaintext(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            crate::bun::capabilities::StaticCapabilities {
                spec_redaction: self.spec_redaction,
                ..Default::default()
            },
            crate::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
            None,
        );
        match self.known {
            Some(known) => router.layer(axum::Extension(known)),
            None => router,
        }
    }
}

async fn get(app: Router, uri: &str, bearer: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut request = axum::http::Request::builder().uri(uri);
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

// ---------------------------------------------------------------------------
// Deploy history
// ---------------------------------------------------------------------------

fn history_peer(entries: Vec<DeployHistoryEntry>) -> Router {
    Router::new().route(
        "/v1/deploys/history/{app}",
        axum::routing::get(move |Query(params): Params| {
            let entries = entries.clone();
            async move {
                require_local(&params)?;
                let namespace = params.get("namespace").cloned().unwrap_or_default();
                Ok::<_, StatusCode>(Json(ClusterDeployHistory {
                    app: "web".into(),
                    namespace,
                    history: crate::bun::cluster_view::tag_rows(vec![(
                        "ignored-by-the-merge".to_string(),
                        entries,
                    )]),
                    warnings: Vec::new(),
                    spec_redaction: Default::default(),
                    rollouts: Vec::new(),
                    rollout_in_flight: None,
                    rollout_waiting_on: Vec::new(),
                }))
            }
        }),
    )
}

#[tokio::test]
async fn deploy_history_merges_every_members_record_with_its_node() {
    let peer = serve_peer(history_peer(vec![history_entry("web", "default", 2, 200)])).await;
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.history = vec![
        history_entry("web", "default", 1, 100),
        history_entry("web", "other", 9, 150),
    ];
    setup.members = Some(members(&[("peer", peer)]));
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/deploys/history/web?namespace=default", None).await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterDeployHistory = serde_json::from_slice(&body).unwrap();
    let rows: Vec<(&str, u64)> = view
        .history
        .iter()
        .map(|entry| (entry.node.as_str(), entry.row.id.0))
        .collect();
    assert_eq!(rows, [("local", 1), ("peer", 2)]);
    assert!(view.warnings.is_empty(), "{:?}", view.warnings);
}

/// A deploy recorded with a plain secret in its env and an API key in an
/// inline config file.
fn history_entry_with_secrets() -> DeployHistoryEntry {
    let spec: crate::config::app::AppSpec = toml::from_str(
        "image = \"web:v1\"\n\
         [env]\nDB_PASSWORD = \"hunter2\"\nPOOL_SIZE = \"5\"\n\
         [[config_file]]\npath = \"/etc/app.conf\"\ncontent = \"api_key=abc123\"\n",
    )
    .unwrap();
    let mut entry = history_entry("web", "default", 1, 100);
    entry.spec = Some(Box::new(spec));
    entry
}

/// The history route answers with each recorded spec. Like the spec route
/// (#1322), it must leave out env values and inline config content for
/// any caller but a peer node (#2400).
#[tokio::test]
async fn deploy_history_leaves_out_env_values_and_config_content() {
    let reader = crate::sesame::token::create_token(
        "reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.history = vec![history_entry_with_secrets()];
    setup.tokens = vec![reader.token.clone()];
    let app = setup.router().await;

    let (status, body) = get(
        app,
        "/v1/deploys/history/web?namespace=default",
        Some(&reader.plaintext),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    assert!(!body.contains("hunter2"), "{body}");
    assert!(!body.contains("abc123"), "{body}");
    // The rest of the spec is still there to read.
    let view: ClusterDeployHistory = serde_json::from_str(&body).unwrap();
    let spec = view.history[0].row.spec.as_ref().unwrap();
    assert_eq!(spec.image.as_deref(), Some("web:v1"));
    assert!(spec.env.contains_key("DB_PASSWORD"));
    // Plain config is shown (#2857).
    assert_eq!(
        spec.env.get("POOL_SIZE"),
        Some(&crate::config::EnvValue::Plain("5".into()))
    );
}

/// `[security] spec_redaction = "all"` hides plain config in the history's
/// specs too (#2857).
#[tokio::test]
async fn strict_spec_redaction_hides_plain_config_in_deploy_history() {
    let reader = crate::sesame::token::create_token(
        "reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.history = vec![history_entry_with_secrets()];
    setup.tokens = vec![reader.token.clone()];
    setup.spec_redaction = crate::bun::spec_read::SpecRedaction::All;
    let app = setup.router().await;

    let (status, body) = get(
        app,
        "/v1/deploys/history/web?namespace=default",
        Some(&reader.plaintext),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterDeployHistory = serde_json::from_slice(&body).unwrap();
    let spec = view.history[0].row.spec.as_ref().unwrap();
    assert_eq!(
        spec.env.get("POOL_SIZE"),
        Some(&crate::config::EnvValue::Plain(
            crate::redact::REDACTED.into()
        ))
    );
}

/// #2857: strictest wins. A node in the default mode collecting history
/// from a peer set to `all` hides plain config in every entry, its own
/// included.
#[tokio::test]
async fn a_strict_peer_makes_the_whole_history_strict() {
    let mut peer = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    peer.spec_redaction = crate::bun::spec_read::SpecRedaction::All;
    let peer = serve_peer(peer.router().await).await;

    let reader = crate::sesame::token::create_token(
        "reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.history = vec![history_entry_with_secrets()];
    setup.tokens = vec![reader.token.clone()];
    setup.members = Some(members(&[("peer", peer)]));
    let app = setup.router().await;

    let (status, body) = get(
        app,
        "/v1/deploys/history/web?namespace=default",
        Some(&reader.plaintext),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterDeployHistory = serde_json::from_slice(&body).unwrap();
    assert!(view.warnings.is_empty(), "{:?}", view.warnings);
    assert_eq!(
        view.spec_redaction,
        crate::bun::spec_read::SpecRedaction::All
    );
    let spec = view.history[0].row.spec.as_ref().unwrap();
    assert_eq!(
        spec.env.get("POOL_SIZE"),
        Some(&crate::config::EnvValue::Plain(
            crate::redact::REDACTED.into()
        ))
    );
}

/// An agent loop that answers only `AppConfig`, with `spec` for every app.
fn spec_agent(spec: crate::config::app::AppSpec) -> mpsc::Sender<AgentCommand> {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(command) = cmd_rx.recv().await {
            if let AgentCommand::AppConfig { response, .. } = command {
                let _ = response.send(Some(spec.clone()));
            }
        }
    });
    cmd_tx
}

fn spec_with_plain_config() -> crate::config::app::AppSpec {
    toml::from_str(
        "image = \"web:v1\"\n[env]\nPOOL_SIZE = \"5\"\nDB_PASSWORD = \"hunter2\"\n\
         GH = \"ghp_abcdefghijklmnopqrstuvwxyz0123\"\n",
    )
    .unwrap()
}

async fn get_with_cookie(app: Router, uri: &str, cookie: &str) -> (StatusCode, Vec<u8>) {
    let request = axum::http::Request::builder()
        .uri(uri)
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

/// #2857: a node with no council answers the spec read from its own
/// agent, and its strict setting still hides every plain value.
#[tokio::test]
async fn a_node_without_a_council_reads_a_spec_in_strict_mode() {
    let reader = crate::sesame::token::create_token(
        "reader",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let mut setup = Setup::new(spec_agent(spec_with_plain_config()));
    setup.tokens = vec![reader.token.clone()];
    setup.spec_redaction = crate::bun::spec_read::SpecRedaction::All;
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/apps/web/default/spec", Some(&reader.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let view: crate::bun::spec_read::AppSpecView = serde_json::from_slice(&body).unwrap();
    assert_eq!(view.mode, crate::bun::spec_read::SpecRedaction::All);
    for key in ["POOL_SIZE", "DB_PASSWORD", "GH"] {
        assert_eq!(
            view.spec.env[key],
            crate::config::EnvValue::Plain(crate::redact::REDACTED.into()),
            "{key}"
        );
    }
}

/// #2857: an agent's token and a browser session read the same spec, with
/// the same values hidden: neither kind of caller gets a looser rule.
#[tokio::test]
async fn an_agent_token_and_a_browser_session_read_the_same_redaction() {
    let mut agent = crate::sesame::token::create_token(
        "agent",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    agent.token.kind = crate::sesame::types::TokenKind::Agent;
    let human = crate::sesame::token::create_token(
        "alice",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let mut setup = Setup::new(spec_agent(spec_with_plain_config()));
    setup.tokens = vec![agent.token.clone(), human.token.clone()];
    let app = setup.router().await;

    let (status, by_agent) = get(
        app.clone(),
        "/v1/apps/web/default/spec",
        Some(&agent.plaintext),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&by_agent)
    );

    let login = app
        .clone()
        .oneshot(
            axum::http::Request::post("/ui/session")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={}", human.plaintext)))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get("set-cookie")
        .expect("login set a session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let (status, by_session) = get_with_cookie(app, "/v1/apps/web/default/spec", &cookie).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&by_session)
    );

    assert_eq!(by_agent, by_session);
    let view: crate::bun::spec_read::AppSpecView = serde_json::from_slice(&by_agent).unwrap();
    assert_eq!(
        view.spec.env["POOL_SIZE"],
        crate::config::EnvValue::Plain("5".into())
    );
    let body = String::from_utf8(by_agent).unwrap();
    assert!(
        !body.contains("hunter2") && !body.contains("ghp_abc"),
        "{body}"
    );
}

/// A rollback picks its target from every node's history, read over this
/// same route with the node's service token, and applies it. A peer must
/// still get the spec as it was deployed (#2400), and so must one on a
/// cluster with no tokens yet, which has no token to send.
#[tokio::test]
async fn a_peer_reading_history_for_a_rollback_still_gets_the_full_spec() {
    for service_token in [Some("rbrg_service"), None] {
        a_peer_gets_the_full_spec(service_token).await;
    }
}

async fn a_peer_gets_the_full_spec(service_token: Option<&str>) {
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.history = vec![history_entry_with_secrets()];
    setup.service_token = service_token.map(str::to_string);
    let app = setup.router().await;

    let (status, body) = get(
        app,
        "/v1/deploys/history/web?namespace=default&local=true",
        service_token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterDeployHistory = serde_json::from_slice(&body).unwrap();
    let history: Vec<DeployHistoryEntry> = view.history.into_iter().map(|row| row.row).collect();
    // The app now runs v2, so the recorded v1 is the one to go back to.
    let current: crate::config::app::AppSpec = toml::from_str("image = \"web:v2\"").unwrap();
    let target = crate::bun::cluster_view::rollback_target(&history, Some(&current)).unwrap();
    assert_eq!(
        target.env.get("DB_PASSWORD"),
        Some(&crate::config::EnvValue::Plain("hunter2".into()))
    );
    assert_eq!(
        target.config_file[0].content.as_deref(),
        Some("api_key=abc123")
    );
}

#[tokio::test]
async fn deploy_history_names_a_member_that_did_not_answer() {
    let dead = dead_address();
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.history = vec![history_entry("web", "default", 1, 100)];
    setup.members = Some(members(&[("gone", dead)]));
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/deploys/history/web?namespace=default", None).await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterDeployHistory = serde_json::from_slice(&body).unwrap();
    assert_eq!(view.history.len(), 1, "this node's own record survives");
    assert_eq!(view.warnings.len(), 1, "{:?}", view.warnings);
    assert!(view.warnings[0].contains("gone"), "{:?}", view.warnings);
}

#[tokio::test]
async fn a_peer_asked_for_its_own_history_does_not_fan_out_again() {
    let dead = dead_address();
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.history = vec![history_entry("web", "default", 1, 100)];
    setup.members = Some(members(&[("gone", dead)]));
    let app = setup.router().await;

    let (status, body) = get(
        app,
        "/v1/deploys/history/web?namespace=default&local=true",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterDeployHistory = serde_json::from_slice(&body).unwrap();
    assert_eq!(view.history.len(), 1);
    assert!(view.warnings.is_empty(), "{:?}", view.warnings);
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

fn record(store: &mut EventStore, timestamp: u64, message: &str) {
    store.record(
        timestamp,
        EventKind::Deploy,
        EventSeverity::Info,
        Some("web".into()),
        Some("default".into()),
        None,
        message.into(),
    );
}

#[tokio::test]
async fn events_merge_every_members_newest_with_their_node() {
    let mut peer_store = EventStore::new();
    record(&mut peer_store, 20, "peer deployed");
    record(&mut peer_store, 40, "peer restarted");
    let peer_events = peer_store.recent(100, None, None);
    let peer = serve_peer(Router::new().route(
        "/v1/events",
        axum::routing::get(move |Query(params): Params| {
            let events = peer_events.clone();
            async move {
                require_local(&params)?;
                Ok::<_, StatusCode>(Json(ClusterEvents {
                    events,
                    warnings: Vec::new(),
                }))
            }
        }),
    ))
    .await;
    let mut local_store = EventStore::new();
    record(&mut local_store, 10, "local deployed");
    record(&mut local_store, 30, "local stopped");

    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.events = Some(Arc::new(RwLock::new(local_store)));
    setup.members = Some(members(&[("peer", peer)]));
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/events?limit=3", None).await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterEvents = serde_json::from_slice(&body).unwrap();
    let rows: Vec<(&str, &str)> = view
        .events
        .iter()
        .map(|event| (event.node.as_deref().unwrap(), event.message.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("peer", "peer deployed"),
            ("local", "local stopped"),
            ("peer", "peer restarted"),
        ]
    );
    assert!(view.warnings.is_empty(), "{:?}", view.warnings);
}

#[tokio::test]
async fn events_name_a_member_that_did_not_answer() {
    let dead = dead_address();
    let mut local_store = EventStore::new();
    record(&mut local_store, 10, "local deployed");
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.events = Some(Arc::new(RwLock::new(local_store)));
    setup.members = Some(members(&[("gone", dead)]));
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/events", None).await;
    assert_eq!(status, StatusCode::OK);
    let view: ClusterEvents = serde_json::from_slice(&body).unwrap();
    assert_eq!(view.events.len(), 1);
    assert!(
        view.warnings.iter().any(|warning| warning.contains("gone")),
        "{:?}",
        view.warnings
    );
}

/// #1322: a scoped token's events are filtered before the newest `limit`
/// are taken, on every node's answer. A busy namespace elsewhere in the
/// cluster can't push this token's older events out of the window.
#[tokio::test]
async fn a_scoped_token_keeps_its_events_when_another_namespace_is_busy() {
    let mut peer_store = EventStore::new();
    for index in 0..crate::bun::events::EVENT_BUFFER_CAP {
        peer_store.record(
            100 + index as u64,
            EventKind::Deploy,
            EventSeverity::Info,
            Some("noisy".into()),
            Some("other".into()),
            None,
            format!("noisy {index}"),
        );
    }
    let peer_events = peer_store.recent(crate::bun::events::EVENT_BUFFER_CAP, None, None);
    let peer = serve_peer(Router::new().route(
        "/v1/events",
        axum::routing::get(move |Query(params): Params| {
            let events = peer_events.clone();
            async move {
                require_local(&params)?;
                Ok::<_, StatusCode>(Json(ClusterEvents {
                    events,
                    warnings: Vec::new(),
                }))
            }
        }),
    ))
    .await;
    let mut local_store = EventStore::new();
    for (timestamp, message) in [(10, "db deployed"), (20, "db restarted")] {
        local_store.record(
            timestamp,
            EventKind::Deploy,
            EventSeverity::Info,
            Some("db".into()),
            Some("pg".into()),
            None,
            message.into(),
        );
    }
    let controller = crate::sesame::token::create_token(
        "pg-failover",
        crate::sesame::types::ApiRole::Deployer,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["pg".to_string()]),
        },
        None,
    )
    .unwrap();
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.events = Some(Arc::new(RwLock::new(local_store)));
    setup.members = Some(members(&[("peer", peer)]));
    setup.tokens = vec![controller.token];
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/events?limit=10", Some(&controller.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let view: ClusterEvents = serde_json::from_slice(&body).unwrap();
    let messages: Vec<&str> = view
        .events
        .iter()
        .map(|event| event.message.as_str())
        .collect();
    assert_eq!(messages, ["db deployed", "db restarted"]);
}

// ---------------------------------------------------------------------------
// Dashboard node page
// ---------------------------------------------------------------------------

fn instance(id: &str) -> InstanceStatus {
    serde_json::from_value(serde_json::json!({
        "id": id, "app_name": "web", "namespace": "default", "state": "ready",
        "restart_count": 0, "host_port": null, "pid": null
    }))
    .unwrap()
}

#[tokio::test]
async fn node_page_lists_another_nodes_workloads_without_this_nodes_charts() {
    let peer_statuses = vec![instance("peer-web-0")];
    let peer = serve_peer(Router::new().route(
        "/v1/status",
        axum::routing::get(move || {
            let statuses = peer_statuses.clone();
            async move { Json(statuses) }
        }),
    ))
    .await;
    let mut setup = Setup::new(spawn_agent(vec![instance("local-web-0")], Vec::new()));
    setup.members = Some(members(&[("peer", peer)]));
    let app = setup.router().await;

    let (status, body) = get(app, "/ui/node/peer", None).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).unwrap();
    assert!(
        html.contains("peer-web-0"),
        "the peer's workload is missing"
    );
    assert!(
        !html.contains("local-web-0"),
        "this node's workload is shown as the peer's"
    );
    assert!(
        !html.contains("node_cpu_usage_percent"),
        "this node's CPU chart is drawn under the peer's name"
    );
}

#[tokio::test]
async fn node_page_says_when_that_node_did_not_answer() {
    let dead = dead_address();
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.members = Some(members(&[("gone", dead)]));
    let app = setup.router().await;

    let (status, body) = get(app, "/ui/node/gone", None).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).unwrap();
    assert!(
        html.contains("did not answer"),
        "a silent empty list hides the failure"
    );
}

// ---------------------------------------------------------------------------
// WebSocket log stream
// ---------------------------------------------------------------------------

/// A log WebSocket is authenticated before the upgrade. A token that
/// expires while the socket is open must close it, with a policy-violation
/// Close frame that says why (#2399).
#[tokio::test]
async fn an_open_log_websocket_closes_once_its_token_expires() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    let created = crate::sesame::token::create_token(
        "brief",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        Some(SystemTime::now() + Duration::from_secs(2)),
    )
    .unwrap();
    let mut setup = Setup::new(spawn_agent(Vec::new(), vec!["hello".into()]));
    setup.tokens = vec![created.token.clone()];
    let address = serve_peer(setup.router().await).await;

    let mut request = format!("ws://{address}/v1/ws/logs/web/default")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", created.plaintext).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let close = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(message) = socket.next().await {
            if let Ok(WsMessage::Close(frame)) = message {
                return frame;
            }
        }
        None
    })
    .await
    .expect("the socket outlived its expired token")
    .expect("the socket ended without a Close frame");
    assert_eq!(close.code, CloseCode::Policy);
    assert!(close.reason.contains("expired"), "{close:?}");
}

/// Each WebSocket frame is a [`crate::ketchup::follow::LogFrame`], so the
/// TUI can tell a log line from a "node left" notice.
#[tokio::test]
async fn websocket_log_frames_are_tagged_lines() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let setup = Setup::new(spawn_agent(
        Vec::new(),
        vec!["hello".into(), "world".into()],
    ));
    let app = setup.router().await;
    let address = serve_peer(app).await;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/v1/ws/logs/web/default"))
            .await
            .unwrap();
    let mut frames = Vec::new();
    while frames.len() < 2 {
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("no frame within 5s")
            .unwrap()
            .unwrap();
        if let WsMessage::Text(text) = frame {
            frames.push(serde_json::from_str::<crate::ketchup::follow::LogFrame>(&text).unwrap());
        }
    }
    assert_eq!(
        frames,
        [
            crate::ketchup::follow::LogFrame::Line("hello".into()),
            crate::ketchup::follow::LogFrame::Line("world".into()),
        ]
    );
}

// ---------------------------------------------------------------------------
// Cluster-wide log follow and gossip state (#2926)
// ---------------------------------------------------------------------------

/// A peer that, asked to follow `web` with `local=true`, streams
/// `[peer web-0] tick N` every 100 ms for as long as the stream stays open.
async fn ticking_log_peer() -> SocketAddr {
    serve_peer(Router::new().route(
        "/v1/logs/web/default",
        axum::routing::get(|Query(params): Params| async move {
            require_local(&params)?;
            let ticks = futures_util::stream::unfold(0u64, |tick| async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let event = Event::default().data(format!("[peer web-0] tick {tick}"));
                Some((Ok::<_, std::convert::Infallible>(event), tick + 1))
            });
            Ok::<_, StatusCode>(Sse::new(ticks).into_response())
        }),
    ))
    .await
}

/// What gossip says about each member, as `bun` publishes it: the
/// remembered-member table with every state, and the live-only table.
struct Gossip {
    known: KnownMembers,
    live: Arc<RwLock<Vec<NodeMembershipInfo>>>,
}

impl Gossip {
    fn new() -> Self {
        Self {
            known: KnownMembers::default(),
            live: Arc::new(RwLock::new(Vec::new())),
        }
    }

    async fn set(&self, members: &[(&str, SocketAddr, crate::mustard::state::NodeState)]) {
        let roster: Vec<RosterMember> = members
            .iter()
            .map(|(name, address, state)| RosterMember {
                info: NodeMembershipInfo {
                    node_id: crate::meat::NodeId::new(*name),
                    address: *address,
                    api_advertised: true,
                    jobs: None,
                },
                gossip_address: *address,
                state: *state,
                incarnation: 1,
                labels: crate::meat::NodeLabels::Heard(Default::default()),
            })
            .collect();
        *self.live.write().await = roster
            .iter()
            .filter(|member| member.state == crate::mustard::state::NodeState::Alive)
            .map(|member| member.info.clone())
            .collect();
        self.known
            .refresh(roster, &Default::default(), std::time::Instant::now())
            .await;
    }
}

/// A council on which `db`, a volume app that requires `disk=ssd`, was placed
/// on `peer` once and isn't now, as after a stop: only its last home is known.
async fn council_with_a_waiting_volume_app(tag: &str) -> Arc<crate::council::CouncilNode> {
    use crate::council::RaftRequest;
    use crate::meat::types::{Placement, Resources, SchedulingDecision};

    let council = super::tests::seeded_council(tag).await;
    let app_id = AppId::new("db", "default");
    let spec: Box<crate::config::app::AppSpec> = Box::new(
        toml::from_str(
            "image = \"x:1\"\nplacement = { required = [\"disk=ssd\"] }\n\
             [[volumes]]\npath = \"/data\"\n",
        )
        .unwrap(),
    );
    let apply = RaftRequest::AppSpec {
        app_id: app_id.clone(),
        spec,
    };
    let decision = |placements| {
        RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: app_id.clone(),
            placements,
        })
    };
    let placement = Placement {
        node_id: crate::meat::NodeId::new("peer"),
        resources: Resources::new(100, 64 * 1024 * 1024, 0),
        ordinal: 0,
    };
    for request in [apply, decision(vec![placement]), decision(Vec::new())] {
        let written = super::tests::write_admission_fixture(&council, request)
            .await
            .unwrap();
        assert!(
            !matches!(written, crate::council::CouncilResponse::Refused { .. }),
            "{written:?}"
        );
    }
    council
}

/// What `GET /v1/diagnostics/apps` says about the first app's volume home.
async fn volume_home_problem(app: Router) -> crate::cluster::home_problem::VolumeHomeProblem {
    let (status, body) = get(app, "/v1/diagnostics/apps", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let apps: Vec<crate::bun::diagnostics::DesiredAppEvidence> =
        serde_json::from_slice(&body).unwrap();
    apps[0].volume_home_problem.clone()
}

/// #3485: the leader answers from its own last pass. Before the first pass of
/// its term, with one from another term, or with one too old, it says that
/// nobody knows, never that nothing is wrong.
#[tokio::test]
async fn the_leader_answers_about_volume_homes_from_a_recent_pass_of_its_own_term() {
    use crate::cluster::home_problem::{
        HomeProblem, HomeProblemCode, LastLook, MAX_AGE, VolumeHomeProblem,
    };

    let council = council_with_a_waiting_volume_app("home-look").await;
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.council = Some(Arc::clone(&council));
    setup.node_name = Some("local".to_string());
    let app = setup.router().await;
    let problem = HomeProblem::new(0, "peer", HomeProblemCode::Cordoned);
    let look = |term, at| {
        let home = (
            problem.replica,
            (
                crate::meat::NodeId::new(&problem.node),
                problem.code.clone(),
            ),
        );
        let found = [(AppId::new("db", "default"), [home].into())];
        council.keep_look_at_homes(LastLook::new(term, at, found.into(), None));
    };
    let term = council.current_term();
    let now = std::time::Instant::now();

    let before_any = volume_home_problem(app.clone()).await;
    assert_eq!(before_any, VolumeHomeProblem::Unknown);
    look(term, now);
    let fresh = volume_home_problem(app.clone()).await;
    assert_eq!(fresh, VolumeHomeProblem::Problem(problem.clone()));
    look(term - 1, now);
    let another_terms = volume_home_problem(app.clone()).await;
    assert_eq!(another_terms, VolumeHomeProblem::Unknown);
    let old = now - MAX_AGE - Duration::from_secs(1);
    look(term, old);
    assert_eq!(volume_home_problem(app).await, VolumeHomeProblem::Unknown);
}

/// #3454, #3485: the loop `bun` runs leaves what its pass found where the
/// answer reads it, with how long the home's labels have been missing. An app
/// that only waits makes the leader commit nothing, pass after pass, and the
/// answer stays known all the while.
#[tokio::test]
async fn a_pass_that_only_finds_a_wait_is_answered_and_commits_nothing() {
    use crate::cluster::home_problem::{HomeProblemCode, VolumeHomeProblem};
    use crate::mustard::state::NodeState::Alive;

    let council = council_with_a_waiting_volume_app("home-loop").await;
    let peer = crate::meat::NodeId::new("peer");
    let address = SocketAddr::from(([127, 0, 0, 1], 1));
    let gossip = Gossip::new();
    gossip.set(&[("peer", address, Alive)]).await;
    let mut roster = gossip.known.roster().await;
    roster[0].labels = crate::meat::NodeLabels::Unheard;
    gossip
        .known
        .refresh(roster, &Default::default(), std::time::Instant::now())
        .await;
    let (_members, members) =
        tokio::sync::watch::channel(vec![crate::mustard::membership::MembershipSnapshot {
            node_id: peer.clone(),
            address,
            state: Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: crate::meat::NodeLabels::Unheard,
            first_seen: std::time::Instant::now(),
            resources: None,
        }]);
    let report = crate::reporting::types::StateReport {
        has_buildah: false,
        node_id: peer.clone(),
        timestamp: SystemTime::now(),
        running_apps: Vec::new(),
        cached_specs: Vec::new(),
        rollouts: Vec::new(),
        resource_usage: crate::reporting::types::ResourceUsage {
            cpu_used_millicores: 0,
            memory_used_mb: 256,
            disk_used_mb: 0,
            gpu_used: 0,
            gpu_total: 0,
            allocated_ports: Vec::new(),
            cpu_total_millicores: 4000,
            memory_total_mb: 8192,
        },
        event_log: Vec::new(),
        job_reservations: Default::default(),
        capacity_refusals: Vec::new(),
    };
    let (_reports, reports) =
        tokio::sync::watch::channel(crate::reporting::aggregator::AggregatedState {
            leadership_epoch: Some(council.current_term()),
            // Fresh for as long as the test may take.
            receive_deadlines: [(
                peer.clone(),
                tokio::time::Instant::now() + Duration::from_secs(600),
            )]
            .into(),
            reports: [(peer, report)].into(),
            ..Default::default()
        });
    let drain_view = crate::cluster::orchestrate::DrainView::default();
    drain_view.set(gossip.known.clone(), None);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let _admission = crate::cluster::orchestrate::spawn_leader_scheduler(
        Arc::clone(&council),
        members,
        reports,
        crate::cluster::orchestrate::LeaderSchedulerSettings {
            dns_required: false,
            reconstruction: Default::default(),
            stale_node_grace: Duration::from_secs(300),
            report_interval: Duration::from_secs(5),
            drain_view,
            volume_transport: crate::moves::VolumeTransport::InsecureOptIn,
        },
        None,
        None,
        shutdown.clone(),
    );

    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.council = Some(Arc::clone(&council));
    setup.node_name = Some("local".to_string());
    let app = setup.router().await;
    let waits = |answer: &VolumeHomeProblem| {
        answer.problem().is_some_and(|problem| {
            problem.node == "peer" && problem.code == HomeProblemCode::LabelsUnheard
        })
    };
    // A hang guard only: the loop looks within a tick or two.
    tokio::time::timeout(Duration::from_secs(40), async {
        while !waits(&volume_home_problem(app.clone()).await) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the leader's loop never said what db waits for");

    let committed = council.metrics().borrow().last_log_index;
    let first = council.last_look_at_homes().unwrap();
    // Two looks later, so a whole pass ran in between.
    for _ in 0..2 {
        let seen = council.last_look_at_homes().unwrap();
        tokio::time::timeout(Duration::from_secs(60), async {
            while Arc::ptr_eq(&seen, &council.last_look_at_homes().unwrap()) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the loop stopped looking once nothing changed");
    }
    assert!(!Arc::ptr_eq(&first, &council.last_look_at_homes().unwrap()));
    // And it has counted since: one pass follows the last by two seconds.
    let answer = volume_home_problem(app).await;
    assert!(waits(&answer));
    assert!(answer.problem().unwrap().for_secs >= 2, "{answer:?}");
    assert_eq!(council.metrics().borrow().last_log_index, committed);
    shutdown.cancel();
}

/// A router for node `local` whose council places `web` on node `peer`.
async fn follow_entry(tag: &str, gossip: &Gossip) -> SocketAddr {
    use crate::meat::types::{Placement, Resources, SchedulingDecision};
    let council = super::tests::seeded_council(tag).await;
    let placed = super::tests::write_admission_fixture(
        &council,
        crate::council::RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: AppId::new("web", "default"),
            placements: vec![Placement {
                node_id: crate::meat::NodeId::new("peer"),
                resources: Resources::new(100, 64 * 1024 * 1024, 0),
                ordinal: 0,
            }],
        }),
    )
    .await
    .unwrap();
    assert!(
        !matches!(placed, crate::council::CouncilResponse::Refused { .. }),
        "{placed:?}"
    );
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.council = Some(council);
    setup.members = Some(Arc::clone(&gossip.live));
    setup.known = Some(gossip.known.clone());
    setup.node_name = Some("local".to_string());
    serve_peer(setup.router().await).await
}

/// Open `relish logs web -f`'s stream through the node at `address`; each
/// event arrives on the returned channel.
async fn follow_web(address: SocketAddr) -> mpsc::Receiver<crate::ketchup::sse::SseEvent> {
    use futures_util::StreamExt as _;
    let response = reqwest::get(format!("http://{address}/v1/logs/web/default?follow=true"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (events_tx, events_rx) = mpsc::channel(4096);
    tokio::spawn(async move {
        let mut body = response.bytes_stream();
        let mut decoder = crate::ketchup::sse::SseDecoder::default();
        while let Some(Ok(chunk)) = body.next().await {
            for event in decoder.push(&chunk) {
                if events_tx.send(event).await.is_err() {
                    return;
                }
            }
        }
    });
    events_rx
}

fn is_warning(event: &crate::ketchup::sse::SseEvent) -> bool {
    event.event.as_deref() == Some(crate::ketchup::sse::WARNING_EVENT)
}

fn is_peer_tick(event: &crate::ketchup::sse::SseEvent) -> bool {
    !is_warning(event) && event.data.starts_with("[peer web-0] tick ")
}

/// Read events until one `wanted` accepts, which is returned; panics with
/// everything seen if none arrives within `within`.
async fn wait_for_event(
    events: &mut mpsc::Receiver<crate::ketchup::sse::SseEvent>,
    within: Duration,
    wanted: impl Fn(&crate::ketchup::sse::SseEvent) -> bool,
) -> crate::ketchup::sse::SseEvent {
    let deadline = tokio::time::Instant::now() + within;
    let mut seen = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Some(event)) if wanted(&event) => return event,
            Ok(Some(event)) => seen.push(event),
            Ok(None) => panic!("the follow ended; saw {seen:?}"),
            Err(_) => panic!("no such event within {within:?}; saw {seen:?}"),
        }
    }
}

/// Every event that arrives within `window`.
async fn events_within(
    events: &mut mpsc::Receiver<crate::ketchup::sse::SseEvent>,
    window: Duration,
) -> Vec<crate::ketchup::sse::SseEvent> {
    let deadline = tokio::time::Instant::now() + window;
    let mut seen = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
        seen.push(event);
    }
    seen
}

/// #2926: the follow read the live-only membership, so a node gossip
/// marked suspect for a moment was dropped with "left the cluster" and its
/// new lines were lost until it was alive again. A suspect node is still
/// followed; a dead one is named as dead, and followed again once it's back.
#[tokio::test]
async fn a_follow_keeps_a_suspect_node_and_names_a_dead_one_until_it_returns() {
    use crate::mustard::state::NodeState::{Alive, Dead, Suspect};
    let peer = ticking_log_peer().await;
    let gossip = Gossip::new();
    let local = dead_address();
    gossip
        .set(&[("local", local, Alive), ("peer", peer, Alive)])
        .await;
    let entry = follow_entry("follow-suspect", &gossip).await;
    let mut events = follow_web(entry).await;
    wait_for_event(&mut events, Duration::from_secs(10), is_peer_tick).await;

    // Suspect for two refreshes: no warning, and the lines keep coming.
    gossip
        .set(&[("local", local, Alive), ("peer", peer, Suspect)])
        .await;
    let while_suspect = events_within(
        &mut events,
        2 * super::logs::LOG_FOLLOW_REFRESH + Duration::from_millis(500),
    )
    .await;
    let warnings: Vec<_> = while_suspect
        .iter()
        .filter(|event| is_warning(event))
        .collect();
    assert!(warnings.is_empty(), "{warnings:?}");
    let tail = &while_suspect[while_suspect.len().saturating_sub(5)..];
    assert!(
        tail.len() == 5 && tail.iter().all(is_peer_tick),
        "the suspect node's lines stopped: {tail:?}"
    );

    // Dead: one warning naming the state, and its stream stops.
    gossip
        .set(&[("local", local, Alive), ("peer", peer, Dead)])
        .await;
    let warning = wait_for_event(&mut events, Duration::from_secs(10), is_warning).await;
    assert_eq!(
        warning.data,
        "node peer: gossip marks it dead; no longer following its logs"
    );
    let while_dead = events_within(
        &mut events,
        super::logs::LOG_FOLLOW_REFRESH + Duration::from_millis(500),
    )
    .await;
    assert!(while_dead.is_empty(), "{while_dead:?}");

    // Back: followed again.
    gossip
        .set(&[("local", local, Alive), ("peer", peer, Alive)])
        .await;
    wait_for_event(&mut events, Duration::from_secs(10), is_peer_tick).await;
}

/// #2926: a placed node gossip marks down was skipped in silence, so the
/// follow looked complete without it. It's named once, with its state.
#[tokio::test]
async fn a_follow_names_the_gossip_state_of_a_placed_node_it_cannot_follow() {
    use crate::mustard::state::NodeState::{Alive, Left};
    let gossip = Gossip::new();
    gossip
        .set(&[
            ("local", dead_address(), Alive),
            ("peer", dead_address(), Left),
        ])
        .await;
    let entry = follow_entry("follow-left", &gossip).await;
    let mut events = follow_web(entry).await;
    let warning = wait_for_event(&mut events, Duration::from_secs(10), is_warning).await;
    assert_eq!(
        warning.data,
        "node peer: gossip marks it left; not following its logs"
    );
    let later = events_within(&mut events, 2 * super::logs::LOG_FOLLOW_REFRESH).await;
    assert!(later.is_empty(), "warned more than once: {later:?}");
}

/// #2926: a suspect node is asked, but one that really has gone fails to
/// connect on every refresh. Its warning says gossip suspects it, once.
#[tokio::test]
async fn a_suspect_nodes_failed_stream_is_named_as_suspect_once() {
    use crate::mustard::state::NodeState::{Alive, Suspect};
    let gossip = Gossip::new();
    gossip
        .set(&[
            ("local", dead_address(), Alive),
            ("peer", dead_address(), Suspect),
        ])
        .await;
    let entry = follow_entry("follow-suspect-fails", &gossip).await;
    let mut events = follow_web(entry).await;
    let warning = wait_for_event(&mut events, Duration::from_secs(10), is_warning).await;
    assert!(
        warning
            .data
            .starts_with("node peer (gossip marks it suspect): log stream failed"),
        "{}",
        warning.data
    );
    let later = events_within(
        &mut events,
        2 * super::logs::LOG_FOLLOW_REFRESH + Duration::from_millis(500),
    )
    .await;
    assert!(later.is_empty(), "warned more than once: {later:?}");
}

// ---------------------------------------------------------------------------
// Live event stream
// ---------------------------------------------------------------------------

/// A peer that answers `/v1/events` the way another node does: its backlog
/// as JSON, or, asked to follow with `local=true`, `live` over SSE and then
/// nothing more.
async fn events_peer(
    backlog: Vec<crate::bun::events::ClusterEvent>,
    live: crate::bun::events::ClusterEvent,
) -> SocketAddr {
    use futures_util::StreamExt as _;
    serve_peer(Router::new().route(
        "/v1/events",
        axum::routing::get(move |Query(params): Params| {
            let backlog = backlog.clone();
            let live = live.clone();
            async move {
                require_local(&params)?;
                if params.get("follow").map(String::as_str) != Some("true") {
                    return Ok::<_, StatusCode>(
                        Json(ClusterEvents {
                            events: backlog,
                            warnings: Vec::new(),
                        })
                        .into_response(),
                    );
                }
                let json = serde_json::to_string(&live).unwrap();
                let stream = futures_util::stream::once(async move {
                    Ok::<_, std::convert::Infallible>(Event::default().data(json))
                })
                .chain(futures_util::stream::pending());
                Ok(Sse::new(stream).into_response())
            }
        }),
    ))
    .await
}

/// F07 part 2: the live event stream covers the cluster. It used to send
/// only the connected node's events, so the TUI refreshed the merged
/// history every 2 s instead. Now it opens with every member's recent
/// events, then relays each member's new ones as they happen, each tagged
/// with its node and its recorder.
#[tokio::test]
async fn the_live_event_stream_merges_every_members_events() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let mut peer_store = EventStore::new();
    record(&mut peer_store, 20, "peer earlier");
    let mut peer_live = EventStore::new();
    record(&mut peer_live, 50, "peer live");
    let peer = events_peer(
        peer_store.recent(100, None, None),
        peer_live.recent(1, None, None).remove(0),
    )
    .await;

    let mut local_store = EventStore::new();
    record(&mut local_store, 10, "local earlier");
    let local_store = Arc::new(RwLock::new(local_store));
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.events = Some(Arc::clone(&local_store));
    setup.members = Some(members(&[("peer", peer)]));
    let address = serve_peer(setup.router().await).await;

    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/v1/ws/events"))
        .await
        .unwrap();
    let mut seen: Vec<(String, String)> = Vec::new();
    let mut recorded_live = false;
    while seen.len() < 4 {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .unwrap_or_else(|_| panic!("stalled after {seen:?}"))
            .unwrap()
            .unwrap();
        if let WsMessage::Text(text) = frame {
            let event: crate::bun::events::ClusterEvent = serde_json::from_str(&text).unwrap();
            // These events name no node, so the node that recorded each is
            // both its node and its recorder (#3170).
            assert_eq!(event.recorder, event.node, "{text}");
            seen.push((event.node.unwrap_or_default(), event.message));
        }
        // Once the backlog is in, something new happens on this node.
        if seen.len() == 2 && !recorded_live {
            recorded_live = true;
            record(&mut *local_store.write().await, 60, "local live");
        }
    }
    assert_eq!(
        seen[..2],
        [
            ("local".to_string(), "local earlier".to_string()),
            ("peer".to_string(), "peer earlier".to_string()),
        ],
        "the backlog is every member's, oldest first"
    );
    let mut live = seen[2..].to_vec();
    live.sort();
    assert_eq!(
        live,
        [
            ("local".to_string(), "local live".to_string()),
            ("peer".to_string(), "peer live".to_string()),
        ]
    );
}

/// The live stream drops an event the backlog already sent by who recorded
/// it, not by the node it's about (#3170): the leader's event about node-2
/// and node-2's own event can share a sequence number and a second.
#[test]
fn the_live_stream_tells_events_apart_by_their_recorder() {
    let recorded = |recorder: &str| {
        let mut store = EventStore::new();
        record(&mut store, 30, "about node-2");
        let mut event = store.recent(1, None, None).remove(0);
        event.node = Some("node-2".to_string());
        event.recorder = Some(recorder.to_string());
        event
    };
    assert_ne!(
        status::live_event_identity(&recorded("node-1")),
        status::live_event_identity(&recorded("node-2"))
    );
    assert_eq!(
        status::live_event_identity(&recorded("node-2")),
        status::live_event_identity(&recorded("node-2"))
    );
}

/// The per-node live feed a merged stream reads: `follow=true&local=true`
/// streams this node's new events over SSE, tagged with its name.
#[tokio::test]
async fn a_node_streams_its_own_new_events_on_request() {
    use futures_util::StreamExt as _;

    let local_store = Arc::new(RwLock::new(EventStore::new()));
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.events = Some(Arc::clone(&local_store));
    let address = serve_peer(setup.router().await).await;

    let response = reqwest::get(format!("http://{address}/v1/events?follow=true&local=true"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    record(&mut *local_store.write().await, 70, "fresh");
    let mut body = response.bytes_stream();
    let mut decoder = crate::ketchup::sse::SseDecoder::default();
    let event = loop {
        let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("no event within 5s")
            .unwrap()
            .unwrap();
        if let Some(event) = decoder.push(&chunk).into_iter().next() {
            break event;
        }
    };
    let event: crate::bun::events::ClusterEvent = serde_json::from_str(&event.data).unwrap();
    assert_eq!(event.message, "fresh");
    assert_eq!(event.node.as_deref(), Some("local"));
}

// ---------------------------------------------------------------------------
// API tokens (F05 I2)
// ---------------------------------------------------------------------------

/// A council whose token store holds `tokens`, and the same tokens for the
/// router's auth layer.
async fn council_with_tokens(
    tag: &str,
    tokens: &[crate::sesame::types::ApiToken],
) -> Arc<crate::council::CouncilNode> {
    let council = super::tests::seeded_council(tag).await;
    for token in tokens {
        council
            .write(crate::council::RaftRequest::CreateApiToken(token.clone()))
            .await
            .unwrap();
    }
    council
}

fn token_named<'a>(
    view: &'a crate::bun::cluster_view::ClusterTokens,
    name: &str,
) -> &'a crate::bun::cluster_view::TokenSummary {
    view.tokens
        .iter()
        .find(|token| token.name == name)
        .unwrap_or_else(|| panic!("{name} missing from {:?}", view.tokens))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn token_list_shows_scope_expiry_and_last_use_after_a_request() {
    use crate::sesame::types::{ApiRole, TokenScope};
    let admin =
        crate::sesame::token::create_token("admin", ApiRole::Admin, TokenScope::default(), None)
            .unwrap();
    let expiry = SystemTime::now() + Duration::from_secs(10 * 86_400);
    let mut reader = crate::sesame::token::create_token(
        "reader",
        ApiRole::ReadOnly,
        TokenScope {
            apps: Some(vec!["web".into()]),
            namespaces: Some(vec!["team".into()]),
        },
        Some(expiry),
    )
    .unwrap();
    // An agent's token, so the list must say so: `relish wtf` leaves an
    // agent token's near expiry alone by its kind (#2557, gap 8).
    reader.token.kind = crate::sesame::types::TokenKind::Agent;
    let tokens = vec![admin.token.clone(), reader.token.clone()];
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.council = Some(council_with_tokens("token-last-used", &tokens).await);
    setup.tokens = tokens;
    let app = setup.router().await;

    let before = unix_now();
    let (status, body) = get(app.clone(), "/v1/token/list", Some(&admin.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let view: crate::bun::cluster_view::ClusterTokens = serde_json::from_slice(&body).unwrap();
    let listed = token_named(&view, "reader");
    assert_eq!(listed.role, "read-only");
    assert_eq!(listed.kind, crate::sesame::types::TokenKind::Agent);
    assert_eq!(
        token_named(&view, "admin").kind,
        crate::sesame::types::TokenKind::Human
    );
    assert_eq!(listed.scope.apps, Some(vec!["web".to_string()]));
    assert_eq!(listed.scope.namespaces, Some(vec!["team".to_string()]));
    assert_eq!(
        listed.expires_at,
        Some(
            expiry
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        )
    );
    assert_eq!(listed.last_used, None, "the reader hasn't been used yet");
    assert!(
        token_named(&view, "admin").last_used >= Some(before),
        "the listing request itself is a use of the admin token"
    );

    // The reader authenticates once; the next listing shows when.
    let (status, _) = get(app.clone(), "/v1/status", Some(&reader.plaintext)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = get(app, "/v1/token/list", Some(&admin.plaintext)).await;
    let view: crate::bun::cluster_view::ClusterTokens = serde_json::from_slice(&body).unwrap();
    let last_used = token_named(&view, "reader").last_used;
    assert!(
        last_used >= Some(before) && last_used <= Some(unix_now()),
        "{last_used:?}"
    );
}

/// An agent token's fault grant (#2845) is the one write it holds, so the
/// list names it, and the person who made it; every other token has none.
#[tokio::test]
async fn token_list_shows_an_agent_tokens_fault_grant_and_its_sponsor() {
    use crate::sesame::types::{ApiRole, FaultGrant, TokenKind, TokenScope};
    let admin =
        crate::sesame::token::create_token("admin", ApiRole::Admin, TokenScope::default(), None)
            .unwrap();
    let mut chaos = crate::sesame::token::create_token(
        "holmes-chaos",
        ApiRole::Deployer,
        TokenScope {
            apps: None,
            namespaces: Some(vec!["shop-staging".into()]),
        },
        Some(SystemTime::now() + Duration::from_secs(3_600)),
    )
    .unwrap();
    chaos.token.kind = TokenKind::Agent;
    let grant = FaultGrant {
        sponsor: "admin".into(),
        sponsor_principal: crate::sesame::auth::token_principal_id(&admin.token),
    };
    chaos.token.fault_grant = Some(grant.clone());
    let tokens = vec![admin.token.clone(), chaos.token.clone()];
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.council = Some(council_with_tokens("token-fault-grant", &tokens).await);
    setup.tokens = tokens;
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/token/list", Some(&admin.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let view: crate::bun::cluster_view::ClusterTokens = serde_json::from_slice(&body).unwrap();
    assert_eq!(token_named(&view, "holmes-chaos").fault_grant, Some(grant));
    assert_eq!(token_named(&view, "admin").fault_grant, None);
}

#[tokio::test]
async fn token_list_merges_every_members_last_use_and_names_a_silent_one() {
    use crate::bun::cluster_view::{ClusterTokens, TokenSummary};
    use crate::sesame::types::{ApiRole, TokenScope};
    let admin =
        crate::sesame::token::create_token("admin", ApiRole::Admin, TokenScope::default(), None)
            .unwrap();
    let ci =
        crate::sesame::token::create_token("ci", ApiRole::Deployer, TokenScope::default(), None)
            .unwrap();
    let ci_principal = crate::sesame::auth::token_principal_id(&ci.token);
    // The peer saw `ci` in the future (as far as this node knows), and a
    // token this node has never heard of, which the merge must ignore.
    let peer_view = ClusterTokens {
        tokens: vec![
            TokenSummary {
                name: "ci".into(),
                principal: ci_principal,
                role: "deployer".into(),
                kind: Default::default(),
                scope: TokenScope::default(),
                created_at: 0,
                expires_at: None,
                last_used: Some(4_000_000_000),
                fault_grant: None,
            },
            TokenSummary {
                name: "stranger".into(),
                principal: "token:stranger".into(),
                role: "admin".into(),
                kind: Default::default(),
                scope: TokenScope::default(),
                created_at: 0,
                expires_at: None,
                last_used: Some(4_000_000_001),
                fault_grant: None,
            },
        ],
        warnings: Vec::new(),
    };
    let peer = serve_peer(Router::new().route(
        "/v1/token/list",
        axum::routing::get(move |Query(params): Params| {
            let view = peer_view.clone();
            async move {
                require_local(&params)?;
                Ok::<_, StatusCode>(Json(view))
            }
        }),
    ))
    .await;
    let dead = dead_address();

    let tokens = vec![admin.token.clone(), ci.token.clone()];
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.council = Some(council_with_tokens("token-merge", &tokens).await);
    setup.tokens = tokens;
    setup.members = Some(members(&[("peer", peer), ("gone", dead)]));
    let app = setup.router().await;

    let (status, body) = get(app, "/v1/token/list", Some(&admin.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let view: ClusterTokens = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = view.tokens.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        ["admin", "ci"],
        "only the tokens in this node's store"
    );
    assert_eq!(token_named(&view, "ci").last_used, Some(4_000_000_000));
    assert_eq!(view.warnings.len(), 1, "{:?}", view.warnings);
    assert!(view.warnings[0].contains("gone"), "{:?}", view.warnings);
}

/// A peer answers its share for the node fan-out, which presents the
/// service token. That principal may read the local answer, but it still
/// can't ask for the cluster-wide list: it stays off user management.
#[tokio::test]
async fn the_service_principal_reads_only_a_nodes_own_token_list() {
    use crate::sesame::types::{ApiRole, TokenScope};
    let admin =
        crate::sesame::token::create_token("admin", ApiRole::Admin, TokenScope::default(), None)
            .unwrap();
    let service = crate::sesame::token::derive_service_token(&[3u8; 32]).unwrap();
    let tokens = vec![admin.token.clone()];
    let mut setup = Setup::new(spawn_agent(Vec::new(), Vec::new()));
    setup.council = Some(council_with_tokens("token-service", &tokens).await);
    setup.tokens = tokens;
    setup.service_token = Some(service.clone());
    let app = setup.router().await;

    let (status, body) = get(app.clone(), "/v1/token/list?local=true", Some(&service)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (status, _) = get(app, "/v1/token/list", Some(&service)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
