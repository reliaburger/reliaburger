//! `GET /v1/cluster/summary` and `GET /v1/cluster/capacity` through the
//! real router: what each section's source says when every node answers,
//! when a peer doesn't, and for a scoped token.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::NodeMembershipInfo;
use crate::bun::agent::BunAgent;
use crate::bun::summary::{ClusterCapacity, ClusterSummary, Source};
use crate::grill::mock::MockGrill;
use crate::grill::port::PortAllocator;
use crate::ketchup::log_store::LogStore;
use crate::ketchup::types::LogStream;
use crate::mayo::store::MayoStore;
use crate::mayo::types::{MetricKey, Sample};
use crate::meat::NodeId;
use crate::reporting::aggregator::AggregatedState;
use crate::reporting::types::{ResourceUsage, StateReport};

/// What a test router is built with.
#[derive(Default)]
struct Fixture {
    tokens: Vec<crate::sesame::types::ApiToken>,
    council: Option<Arc<crate::council::CouncilNode>>,
    membership: Vec<NodeMembershipInfo>,
    aggregated: Option<AggregatedState>,
    stores: bool,
}

/// A router over a running mock agent, named `node-1`.
fn router(fixture: Fixture, shutdown: &CancellationToken) -> (Router, Vec<tempfile::TempDir>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let mut agent = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        cmd_rx,
        shutdown.clone(),
    );
    tokio::spawn(async move { agent.run().await });
    let mut dirs = Vec::new();
    let (mayo, logs) = if fixture.stores {
        let metrics_dir = tempfile::tempdir().unwrap();
        let mut mayo = MayoStore::new(metrics_dir.path().to_path_buf());
        mayo.insert(
            &MetricKey::simple("node_cpu_usage_percent"),
            Sample::at(1_800_000_000, 42.0),
        );
        let logs_dir = tempfile::tempdir().unwrap();
        let mut logs = LogStore::new(logs_dir.path().to_path_buf());
        logs.append_at(1_800_000_005, "web", "default", LogStream::Stdout, "hello");
        dirs.extend([metrics_dir, logs_dir]);
        (
            Some(Arc::new(RwLock::new(mayo))),
            Some(Arc::new(RwLock::new(logs))),
        )
    } else {
        (None, None)
    };
    let tokens = (!fixture.tokens.is_empty()).then(|| Arc::new(RwLock::new(fixture.tokens)));
    let membership =
        (!fixture.membership.is_empty()).then(|| Arc::new(RwLock::new(fixture.membership)));
    let aggregated = fixture
        .aggregated
        .map(|state| tokio::sync::watch::channel(state).1);
    let app = super::router_with_upgrade(
        cmd_tx,
        mayo,
        logs,
        None,
        None,
        None,
        fixture.council,
        tokens,
        None,
        None,
        membership,
        None,
        None,
        9117,
        None,
        None,
        aggregated,
        "default".to_string(),
        Some("node-1".to_string()),
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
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
    );
    let app = app.layer(axum::Extension(
        crate::mustard::stats::GossipStats::default(),
    ));
    (app, dirs)
}

async fn get(app: &Router, uri: &str, bearer: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut request = axum::http::Request::builder().uri(uri);
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

async fn summary(app: &Router, bearer: Option<&str>) -> ClusterSummary {
    let (status, body) = get(app, "/v1/cluster/summary", bearer).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

fn member(name: &str, address: &str) -> NodeMembershipInfo {
    NodeMembershipInfo {
        node_id: NodeId::new(name),
        address: address.parse().unwrap(),
        api_advertised: true,
        jobs: None,
    }
}

fn report(name: &str, gpu_used: u32, gpu_total: u32) -> StateReport {
    StateReport {
        has_buildah: false,
        node_id: NodeId::new(name),
        timestamp: std::time::SystemTime::now(),
        running_apps: Vec::new(),
        cached_specs: Vec::new(),
        rollouts: Vec::new(),
        resource_usage: ResourceUsage {
            cpu_used_millicores: 500,
            memory_used_mb: 1024,
            disk_used_mb: 0,
            gpu_used,
            gpu_total,
            allocated_ports: Vec::new(),
            cpu_total_millicores: 4000,
            memory_total_mb: 8192,
        },
        event_log: Vec::new(),
        job_reservations: Default::default(),
        capacity_refusals: Vec::new(),
    }
}

fn fresh(reports: Vec<StateReport>) -> AggregatedState {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    AggregatedState {
        news: 0,
        received_at: Default::default(),
        leadership_epoch: None,
        receive_deadlines: reports
            .iter()
            .map(|report| (report.node_id.clone(), deadline))
            .collect(),
        reports: reports
            .into_iter()
            .map(|report| (report.node_id.clone(), report))
            .collect(),
        stale_nodes: Default::default(),
        stale_since: HashMap::new(),
        capability_overdue_since: Default::default(),
        capabilities: HashMap::new(),
        readiness: HashMap::new(),
    }
}

#[tokio::test]
async fn a_standalone_node_answers_with_every_section_marked() {
    let shutdown = CancellationToken::new();
    let (app, _dirs) = router(
        Fixture {
            stores: true,
            ..Fixture::default()
        },
        &shutdown,
    );
    let summary = summary(&app, None).await;
    assert_eq!(summary.answered_by, "node-1");
    assert!(!summary.scoped);
    assert_eq!(summary.apps.source, Source::Complete);
    assert_eq!(summary.council.source, Source::Complete);
    assert_eq!(summary.capacity.source, Source::Missing);
    assert_eq!(
        summary.capacity.reason.as_deref(),
        Some("a standalone node keeps no state reports")
    );
    let logs = summary.logs.value.unwrap();
    assert_eq!(logs.newest_unix_ms, Some(1_800_000_005_000));
    let usage = summary.usage.value.unwrap();
    assert_eq!(usage.newest_sample_unix_ms, Some(1_800_000_000_000));
    assert_eq!(usage.cpu_percent, Some(42.0));
    let gossip = summary.gossip.value.unwrap();
    assert_eq!(gossip.updates_received, 0);
    shutdown.cancel();
}

#[tokio::test]
async fn a_peer_that_does_not_answer_makes_the_summary_partial_and_names_it() {
    let shutdown = CancellationToken::new();
    // Nothing listens on port 9 of loopback, so the peer refuses at once.
    let (app, _dirs) = router(
        Fixture {
            membership: vec![
                member("node-1", "127.0.0.1:9117"),
                member("node-2", "127.0.0.1:9"),
            ],
            ..Fixture::default()
        },
        &shutdown,
    );
    // A hang guard only. Each peer gets `SUMMARY_PEER_TIMEOUT` whether it
    // refuses or stalls, so a 1 s bound couldn't tell the two apart, and
    // on a busy host the local sections alone can come near it (#2955).
    let summary = tokio::time::timeout(std::time::Duration::from_secs(10), summary(&app, None))
        .await
        .expect("the summary waited on a peer that refused");
    assert_eq!(summary.apps.source, Source::Partial);
    let coverage = summary.apps.coverage.unwrap();
    assert_eq!((coverage.answered, coverage.asked), (1, 2));
    let reason = summary.apps.reason.unwrap();
    assert!(reason.starts_with("node-2: "), "{reason}");
    assert_eq!(summary.logs.source, Source::Partial);
    shutdown.cancel();
}

#[tokio::test]
async fn a_peer_that_accepts_and_then_stalls_makes_the_summary_partial_and_names_it() {
    let shutdown = CancellationToken::new();
    // The peer accepts every connection and never answers. The shared
    // cluster client has no overall request timeout, so only
    // `SUMMARY_PEER_TIMEOUT` stops the summary waiting on it for ever.
    let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_address = peer.local_addr().unwrap().to_string();
    let stalled_peer = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((connection, _)) = peer.accept().await {
            held.push(connection);
        }
    });
    let (app, _dirs) = router(
        Fixture {
            membership: vec![
                member("node-1", "127.0.0.1:9117"),
                member("node-2", &peer_address),
            ],
            ..Fixture::default()
        },
        &shutdown,
    );
    // A hang guard only, far past the 700 ms peer timeout: the verdict is
    // that the summary came back at all, partial (#2955).
    let summary = tokio::time::timeout(std::time::Duration::from_secs(30), summary(&app, None))
        .await
        .expect("the summary waited on a peer that stalled");
    assert_eq!(summary.apps.source, Source::Partial);
    let coverage = summary.apps.coverage.unwrap();
    assert_eq!((coverage.answered, coverage.asked), (1, 2));
    let reason = summary.apps.reason.unwrap();
    assert!(reason.starts_with("node-2: "), "{reason}");
    assert!(reason.contains("timed out"), "{reason}");
    assert_eq!(summary.logs.source, Source::Partial);
    stalled_peer.abort();
    shutdown.cancel();
}

#[tokio::test]
async fn brioches_dashboard_shows_the_summary_and_says_partial() {
    let shutdown = CancellationToken::new();
    let (app, _dirs) = router(
        Fixture {
            membership: vec![
                member("node-1", "127.0.0.1:9117"),
                member("node-2", "127.0.0.1:9"),
            ],
            ..Fixture::default()
        },
        &shutdown,
    );
    for uri in ["/", "/ui/fragment/summary"] {
        let (status, body) = get(&app, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let html = String::from_utf8(body).unwrap();
        assert!(html.contains("DEGRADED"), "{uri}: {html}");
        assert!(
            html.contains("partial (1 of 2 nodes)"),
            "a node that didn't answer is named, not dropped: {html}"
        );
        assert!(html.contains("relish nodes --unhealthy"), "{uri}: {html}");
    }
    let (_, page) = get(&app, "/", None).await;
    let page = String::from_utf8(page).unwrap();
    assert!(
        page.contains("hx-get=\"/ui/fragment/summary\""),
        "the summary refreshes on its own: {page}"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn a_scoped_token_gets_its_own_view_and_no_cluster_wide_routes() {
    let shutdown = CancellationToken::new();
    let scoped = crate::sesame::token::create_token(
        "team-a",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".to_string()]),
        },
        None,
    )
    .unwrap();
    let (app, _dirs) = router(
        Fixture {
            tokens: vec![scoped.token],
            stores: true,
            ..Fixture::default()
        },
        &shutdown,
    );
    let summary = summary(&app, Some(&scoped.plaintext)).await;
    assert!(summary.scoped);
    for (name, section) in [
        ("capacity", summary.capacity.reason.as_deref()),
        ("usage", summary.usage.reason.as_deref()),
        ("logs", summary.logs.reason.as_deref()),
        ("alerts", summary.alerts.reason.as_deref()),
    ] {
        assert_eq!(
            section,
            Some(format!("{name} needs an unscoped token").as_str())
        );
    }
    assert_eq!(summary.apps.source, Source::Complete);
    for route in [
        "/v1/cluster/capacity",
        "/v1/cluster/summary/node",
        "/v1/cluster/summary/leader",
    ] {
        let (status, _) = get(&app, route, Some(&scoped.plaintext)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{route}");
    }
    shutdown.cancel();
}

/// #656: `relish wtf` reads a cordon and a drain through the real routes,
/// as `relish nodes` and `relish drain status` do: the marks from the
/// capacity view, the drain from the node's drain route.
#[tokio::test]
async fn wtf_collects_a_cordon_and_its_drain_through_the_api() {
    use crate::cluster::cordon::CordonReason;
    use crate::council::RaftRequest;

    let shutdown = CancellationToken::new();
    let council = super::tests::seeded_council("summary-wtf-cordons").await;
    for request in [
        RaftRequest::Cordon {
            node_id: "node-1".to_string(),
            reason: CordonReason::Operator,
            set_by: "alice".to_string(),
            set_at_unix_ms: 1_797_715_725_000,
        },
        RaftRequest::DrainStart {
            node_id: "node-1".to_string(),
            set_by: "bob".to_string(),
            started_at_unix_secs: 1_797_715_725,
            timeout_secs: 60,
            force: false,
            move_volumes: false,
        },
    ] {
        let answer = council.write(request).await.unwrap();
        assert!(
            !matches!(answer, crate::council::CouncilResponse::Refused { .. }),
            "{answer:?}"
        );
    }
    let (app, _dirs) = router(
        Fixture {
            council: Some(council.clone()),
            membership: vec![member("node-1", "127.0.0.1:9117")],
            aggregated: Some(fresh(vec![report("node-1", 0, 0)])),
            ..Fixture::default()
        },
        &shutdown,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let client = crate::relish::client::BunClient::new(&format!("http://{address}"));
    let inputs = crate::relish::wtf::collect(&client, None).await.unwrap();

    let cordons = inputs
        .cluster
        .cordons
        .value()
        .expect("the cordons were read");
    assert_eq!(cordons.len(), 1, "{cordons:?}");
    assert_eq!(cordons[0].node_id, "node-1");
    assert_eq!(
        cordons[0]
            .cordoned_by
            .iter()
            .map(|mark| (mark.reason, mark.set_by.as_str()))
            .collect::<Vec<_>>(),
        [
            (CordonReason::Operator, "alice"),
            (CordonReason::Drain, "bob")
        ]
    );
    let drain = cordons[0].drain.as_ref().expect("its drain was read");
    assert_eq!(drain.set_by, "bob");
    // node-1 reports that it runs no replica, but this leader has no answer
    // from it to a task sync, so it can't say the node runs no job chunk
    // (#3098): the drain isn't drained, and its minute passed long ago.
    assert!(drain.awaiting_report);
    assert!(drain.job_chunks_running.is_empty());
    assert_eq!(drain.phase, crate::cluster::drain::DrainPhase::TimedOut);

    let report = crate::relish::wtf::diagnose(&inputs);
    assert!(report.ok.iter().all(|ok| ok.id != "cordons"));
    let finding = report
        .warnings
        .iter()
        .find(|finding| finding.id == "drain-timed-out")
        .expect("a timed-out drain");
    assert_eq!(finding.affected_resource, "node.node-1");
    assert_eq!(
        finding.details,
        [
            "started by bob at 2026-12-19T21:28:45Z, timed out 2026-12-19T21:29:45Z",
            "left: no fresh report from node-1 yet",
            "waiting for a fresh report from node-1, to see it stopped what moved",
            "also cordoned by an operator (set by alice at 2026-12-19T21:28:45Z)",
        ]
    );

    server.abort();
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_capacity_route_says_how_old_each_nodes_report_is() {
    let shutdown = CancellationToken::new();
    let council = super::tests::seeded_council("summary-report-age").await;
    let mut reports = fresh(vec![report("node-1", 0, 0)]);
    let received = tokio::time::Instant::now() - std::time::Duration::from_secs(3);
    reports
        .received_at
        .insert(crate::meat::NodeId::new("node-1"), received);
    let (app, _dirs) = router(
        Fixture {
            council: Some(council),
            membership: vec![member("node-1", "127.0.0.1:9117")],
            aggregated: Some(reports),
            ..Fixture::default()
        },
        &shutdown,
    );
    let (status, body) = get(&app, "/v1/cluster/capacity", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let capacity: ClusterCapacity = serde_json::from_slice(&body).unwrap();
    let elapsed = u64::try_from(received.elapsed().as_millis()).unwrap();
    let age = capacity.nodes[0].report_age_ms.expect("the report's age");
    assert!((3_000..=elapsed).contains(&age), "{age} of {elapsed}");

    shutdown.cancel();
}

#[tokio::test]
async fn the_capacity_route_counts_the_gpus_running_instances_hold() {
    let shutdown = CancellationToken::new();
    let council = super::tests::seeded_council("summary-gpu").await;
    let (app, _dirs) = router(
        Fixture {
            council: Some(council),
            membership: vec![member("node-1", "127.0.0.1:9117")],
            aggregated: Some(fresh(vec![report("node-1", 2, 4)])),
            ..Fixture::default()
        },
        &shutdown,
    );
    let (status, body) = get(&app, "/v1/cluster/capacity", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let capacity: ClusterCapacity = serde_json::from_slice(&body).unwrap();
    assert_eq!(capacity.nodes.len(), 1);
    assert_eq!(
        (capacity.nodes[0].gpu_allocated, capacity.nodes[0].gpu_total),
        (2, 4)
    );
    assert_eq!(capacity.nodes[0].cpu_allocated_millicores, 500);

    let summary = summary(&app, None).await;
    assert_eq!(summary.capacity.source, Source::Complete);
    let totals = summary.capacity.value.unwrap();
    assert_eq!((totals.gpu_allocated, totals.gpu_total), (2, 4));
    let council = summary.council.value.unwrap();
    assert_eq!(council.leader.as_deref(), Some("node-1"));
    assert!(council.quorum_ok);
    shutdown.cancel();
}

#[tokio::test]
async fn a_live_node_without_a_fresh_report_makes_capacity_partial() {
    let shutdown = CancellationToken::new();
    let council = super::tests::seeded_council("summary-stale").await;
    let (app, _dirs) = router(
        Fixture {
            council: Some(council),
            membership: vec![
                member("node-1", "127.0.0.1:9117"),
                member("node-2", "127.0.0.1:9"),
            ],
            aggregated: Some(fresh(vec![report("node-1", 0, 0)])),
            ..Fixture::default()
        },
        &shutdown,
    );
    let summary = summary(&app, None).await;
    assert_eq!(summary.capacity.source, Source::Partial);
    assert_eq!(
        summary.capacity.reason.as_deref(),
        Some("node-2: no fresh state report")
    );
    shutdown.cancel();
}

/// #2119, #2106: the node an OS rollout is draining is cordoned in the
/// capacity both `relish nodes` and `relish status` read, named as the
/// rollout's; an operator's cordon is named as theirs, and `relish status`
/// counts each.
#[tokio::test]
async fn a_node_the_os_rollout_is_draining_is_cordoned_by_it() {
    use crate::cluster::cordon::{CordonReason, NodeCordon};
    use crate::council::types::RaftRequest;

    let shutdown = CancellationToken::new();
    let council = super::tests::seeded_council("summary-os-cordon").await;
    let mut rollout = crate::os::rollout::plan(
        "os-1",
        "2026.42.0",
        "https://example/os-channel.json",
        "node-1",
        vec![
            (
                "node-1".into(),
                "127.0.0.1:9117".into(),
                true,
                "2026.41.0".into(),
            ),
            (
                "node-2".into(),
                "127.0.0.1:9".into(),
                false,
                "2026.41.0".into(),
            ),
        ],
        0,
    );
    rollout.nodes[0].phase = crate::os::rollout::OsNodePhase::Draining;
    assert_eq!(rollout.nodes[0].node_id, "node-2", "workers go first");
    council
        .write(RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        })
        .await
        .unwrap();
    council
        .write(RaftRequest::Cordon {
            node_id: "node-1".into(),
            reason: CordonReason::Operator,
            set_by: "alice".into(),
            set_at_unix_ms: 7_000,
        })
        .await
        .unwrap();
    let (app, _dirs) = router(
        Fixture {
            council: Some(council),
            membership: vec![
                member("node-1", "127.0.0.1:9117"),
                member("node-2", "127.0.0.1:9"),
            ],
            aggregated: Some(fresh(vec![report("node-1", 0, 0), report("node-2", 0, 0)])),
            ..Fixture::default()
        },
        &shutdown,
    );

    let (status, body) = get(&app, "/v1/cluster/capacity", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let capacity: ClusterCapacity = serde_json::from_slice(&body).unwrap();
    let cordons: Vec<(&str, bool, Vec<NodeCordon>)> = capacity
        .nodes
        .iter()
        .map(|node| (node.node.as_str(), node.cordoned, node.cordoned_by.clone()))
        .collect();
    let mark = |reason, set_by: &str, set_at_unix_ms| NodeCordon {
        reason,
        set_by: set_by.into(),
        set_at_unix_ms,
    };
    // The rollout's mark carries when its node started draining (the plan
    // above stamped 0); the operator's, the time its write carried. The
    // rollout drains its node through a drain record (#661), whose mark
    // names the rollout too.
    assert_eq!(
        cordons,
        [
            (
                "node-1",
                true,
                vec![mark(CordonReason::Operator, "alice", 7_000)]
            ),
            (
                "node-2",
                true,
                vec![
                    mark(CordonReason::Drain, "OS rollout os-1", 0),
                    mark(CordonReason::OsRollout, "OS rollout os-1", 0)
                ]
            )
        ]
    );

    let nodes = summary(&app, None).await.nodes.value.unwrap();
    assert_eq!(
        (
            nodes.cordoned,
            nodes.cordoned_by_operator,
            nodes.cordoned_by_os_rollout
        ),
        (2, 1, 1)
    );
    shutdown.cancel();
}

/// A drained node that is then stopped, which is what a drain is for, is no
/// live member, so the view has no row for it and it isn't `not_reporting`
/// either. The record still holds it, and `relish wtf` reads that here: on
/// three real nodes it lost the drain with the node, and said that the
/// scheduler would replace what the drain holds stopped (#3485).
#[tokio::test]
async fn a_drained_node_that_left_the_cluster_keeps_its_cordon_and_its_drain() {
    use crate::cluster::cordon::CordonReason;
    use crate::council::RaftRequest;

    let shutdown = CancellationToken::new();
    let council = super::tests::seeded_council("summary-drained-gone").await;
    let answer = council
        .write(RaftRequest::DrainStart {
            node_id: "node-2".to_string(),
            set_by: "bob".to_string(),
            started_at_unix_secs: 1_797_715_725,
            timeout_secs: 60,
            force: true,
            move_volumes: false,
        })
        .await
        .unwrap();
    assert!(
        !matches!(answer, crate::council::CouncilResponse::Refused { .. }),
        "{answer:?}"
    );
    let (app, _dirs) = router(
        Fixture {
            council: Some(council.clone()),
            membership: vec![member("node-1", "127.0.0.1:9117")],
            aggregated: Some(fresh(vec![report("node-1", 0, 0)])),
            ..Fixture::default()
        },
        &shutdown,
    );

    let (status, body) = get(&app, "/v1/cluster/capacity", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let capacity: ClusterCapacity = serde_json::from_slice(&body).unwrap();
    assert!(capacity.not_reporting.is_empty(), "it isn't a live member");
    assert_eq!(
        capacity
            .cordons_of("node-2")
            .iter()
            .map(|mark| (mark.reason, mark.set_by.as_str()))
            .collect::<Vec<_>>(),
        [(CordonReason::Drain, "bob")]
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = crate::relish::client::BunClient::new(&format!("http://{address}"));
    let inputs = crate::relish::wtf::collect(&client, None).await.unwrap();
    let cordons = inputs
        .cluster
        .cordons
        .value()
        .expect("the cordons were read");
    assert_eq!(cordons.len(), 1, "{cordons:?}");
    assert_eq!(cordons[0].node_id, "node-2");
    assert!(cordons[0].drain.is_some(), "its drain was read");

    server.abort();
    shutdown.cancel();
    council.shutdown().await.unwrap();
}

/// #3215: a node the OS rollout is updating has rebooted and has no fresh
/// report yet, so the capacity view leaves it out of `nodes`. It's still
/// cordoned, and the view says so beside `not_reporting`: `relish nodes`
/// and `relish status` read its marks from there, as `relish drain status`
/// reads its drain.
#[tokio::test]
async fn a_node_the_os_rollout_is_updating_stays_cordoned_while_it_does_not_report() {
    use crate::cluster::cordon::{CordonReason, NodeCordon};
    use crate::council::types::RaftRequest;

    let shutdown = CancellationToken::new();
    let council = super::tests::seeded_council("summary-os-updating").await;
    let mut rollout = crate::os::rollout::plan(
        "os-1",
        "2026.42.0",
        "https://example/os-channel.json",
        "node-1",
        vec![
            (
                "node-1".into(),
                "127.0.0.1:9117".into(),
                true,
                "2026.41.0".into(),
            ),
            (
                "node-2".into(),
                "127.0.0.1:9".into(),
                false,
                "2026.41.0".into(),
            ),
        ],
        0,
    );
    rollout.nodes[0].phase = crate::os::rollout::OsNodePhase::Updating;
    assert_eq!(rollout.nodes[0].node_id, "node-2", "workers go first");
    council
        .write(RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        })
        .await
        .unwrap();
    let (app, _dirs) = router(
        Fixture {
            council: Some(council),
            membership: vec![
                member("node-1", "127.0.0.1:9117"),
                member("node-2", "127.0.0.1:9"),
            ],
            // node-2 is back in gossip, but hasn't reported since its reboot.
            aggregated: Some(fresh(vec![report("node-1", 0, 0)])),
            ..Fixture::default()
        },
        &shutdown,
    );

    let (status, body) = get(&app, "/v1/cluster/capacity", None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let capacity: ClusterCapacity = serde_json::from_slice(&body).unwrap();
    assert_eq!(capacity.not_reporting, ["node-2"]);
    let mark = |reason| NodeCordon {
        reason,
        set_by: "OS rollout os-1".into(),
        set_at_unix_ms: 0,
    };
    assert_eq!(
        capacity.cordons_of("node-2"),
        [mark(CordonReason::Drain), mark(CordonReason::OsRollout)]
    );
    assert!(capacity.cordons_of("node-1").is_empty());

    let nodes = summary(&app, None).await.nodes.value.unwrap();
    assert_eq!((nodes.cordoned, nodes.cordoned_by_os_rollout), (1, 1));
    shutdown.cancel();
}

/// `relish batch submit` with profiles registers a manifest whose arrays
/// aren't job runs. `relish jobs` lists it, so `relish status` counts it:
/// one run, finished when its last profile finishes (#2557, gap 12).
#[test]
fn a_finished_batch_manifest_counts_as_one_run_in_the_summary() {
    use crate::config::job::{JobRuntime, JobSpec};
    use crate::meat::index_set::IndexRangeSet;
    use crate::meat::task_array::{ChunkId, TaskArraySpec};
    use crate::meat::task_array_state::ChunkResult;
    use crate::meat::task_array_store::{ManifestCohort, TaskArrayWrite, TaskArrays};

    let template = JobSpec {
        pids: None,
        runtime: JobRuntime::Process,
        image: None,
        command: None,
        schedule: None,
        run_before: Vec::new(),
        memory: None,
        cpu: None,
        env: Default::default(),
        namespace: None,
        exec: Some("/usr/bin/true".into()),
        script: None,
        firewall: None,
        egress: None,
        max_attempts: None,
        task_timeout_secs: None,
        overlap: None,
        replay_unknown: false,
        provenance: None,
    };
    let cohort = |name: &str| ManifestCohort {
        name: name.into(),
        spec: TaskArraySpec {
            chunk_size: 1,
            ..TaskArraySpec::with_count(1)
        },
        template: template.clone(),
    };
    let mut arrays = TaskArrays::default();
    let mut next = 0;
    arrays
        .apply(
            &TaskArrayWrite::RegisterManifest {
                name: "cook-patties".into(),
                namespace: "default".into(),
                request_id: "tour-1".into(),
                cohorts: vec![cohort("small"), cohort("large")],
                submitted_at_epoch_secs: 1_000,
            },
            || {
                next += 1;
                next
            },
        )
        .unwrap();
    let node = NodeId::new("node-1");
    let run_one = |arrays: &mut TaskArrays, batch_id: u64, at: u64| {
        let grant = TaskArrayWrite::Sync {
            now_epoch_secs: at,
            batch_id,
            results: Vec::new(),
            grants: vec![(node.clone(), IndexRangeSet::from_range(0..=0))],
        };
        arrays.apply(&grant, || unreachable!()).unwrap();
        let finished = ChunkResult {
            duration_counts: [0; 16],
            chunk: ChunkId(0),
            attempt: 1,
            succeeded: 1,
            failed_count: 0,
            failed_indices: IndexRangeSet::new(),
            not_run: 0,
            retried: 0,
            retry_causes: Default::default(),
        };
        let done = TaskArrayWrite::Sync {
            now_epoch_secs: at,
            batch_id,
            results: vec![(node.clone(), finished)],
            grants: Vec::new(),
        };
        arrays.apply(&done, || unreachable!()).unwrap();
    };
    let (_, manifest) = arrays.manifests().next().unwrap();
    let profiles: Vec<u64> = manifest.cohorts.iter().map(|(_, id)| *id).collect();

    run_one(&mut arrays, profiles[0], 1_010);
    let runs = super::summary::job_runs_in(&arrays);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].name, "cook-patties");
    assert_eq!(runs[0].state, crate::bun::summary::JobRunState::Running);

    run_one(&mut arrays, profiles[1], 1_020);
    let runs = super::summary::job_runs_in(&arrays);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].state, crate::bun::summary::JobRunState::Succeeded);
    assert_eq!(runs[0].finished_at_unix_seconds, Some(1_020));
}
