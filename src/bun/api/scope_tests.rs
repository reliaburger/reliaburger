//! What a scoped token reads from the cluster-wide status routes: `GET
//! /v1/moves` and `/v1/diagnostics`.
//!
//! Each route is read by three callers, with entries inside and outside
//! their scope seeded: an unscoped reader, whose answer is the whole one; a
//! reader scoped to namespace `team-a`; and a workload's own identity,
//! read-only and scoped to `web` in `team-a`.

use std::collections::BTreeSet;

use super::tests::{LabelledSample, seeded_council, test_setup_with_labelled_metrics};
use super::*;
use crate::council::types::RaftRequest;
use crate::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};
use crate::sesame::auth::AuthContext;
use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn reader(name: &str, apps: Option<&[&str]>, namespaces: Option<&[&str]>) -> AuthContext {
    let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    AuthContext {
        token_name: name.to_string(),
        principal_id: format!("token:{name}"),
        role: crate::sesame::types::ApiRole::ReadOnly,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: crate::sesame::types::ApiRole::ReadOnly,
        scoped_apps: apps.map(owned),
        scoped_namespaces: namespaces.map(owned),
    }
}

/// A read-only token with no scope.
fn unscoped() -> AuthContext {
    reader("everyone", None, None)
}

/// A read-only token scoped to namespace `team-a`.
fn team_a() -> AuthContext {
    reader("team-a", None, Some(&["team-a"]))
}

/// What a verified workload JWT of `web` in `team-a` becomes
/// (`sesame::auth::workload_context`): read-only, its own app and namespace.
fn workload() -> AuthContext {
    reader("workload:team-a/web", Some(&["web"]), Some(&["team-a"]))
}

async fn get_as<T: serde::de::DeserializeOwned>(app: &Router, auth: AuthContext, uri: &str) -> T {
    let mut request = axum::http::Request::get(uri).body(Body::empty()).unwrap();
    request.extensions_mut().insert(auth);
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

/// A router over `council`, with no token store: each request carries the
/// caller's context itself.
fn council_router(council: &Arc<crate::council::CouncilNode>) -> Router {
    let (cmd_tx, _cmd_rx) = mpsc::channel(8);
    router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(council)),
        None,
        None,
        None,
        None,
        None,
        0,
        None,
    )
}

async fn write(council: &crate::council::CouncilNode, request: RaftRequest) {
    let response = council.write(request).await.unwrap();
    assert!(
        !matches!(
            response,
            crate::council::types::CouncilResponse::Refused { .. }
        ),
        "{response:?}"
    );
}

/// Commit `name` in `namespace` from `spec`, placed on `node`.
async fn place_app(
    council: &crate::council::CouncilNode,
    name: &str,
    namespace: &str,
    spec: &str,
    node: &str,
) -> AppId {
    let app_id = AppId::new(name, namespace);
    write(
        council,
        RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: Box::new(toml::from_str(spec).unwrap()),
        },
    )
    .await;
    let expected_log_id = council.desired_state().await.last_applied_log;
    write(
        council,
        RaftRequest::SchedulingDecisions {
            expected_log_id,
            decisions: vec![SchedulingDecision {
                app_id: app_id.clone(),
                placements: vec![Placement {
                    node_id: NodeId::new(node),
                    resources: Resources::new(100, 0, 0),
                    ordinal: 0,
                }],
            }],
        },
    )
    .await;
    app_id
}

const VOLUME_APP: &str = "image = \"db:v1\"\n[[volumes]]\npath = \"/data\"\n";

async fn request_move(
    council: &crate::council::CouncilNode,
    app_id: &AppId,
    source: &str,
    target: &str,
    restore: Option<crate::moves::RestoreSource>,
) {
    let mode = if restore.is_some() {
        crate::moves::MoveMode::Restore
    } else {
        crate::moves::MoveMode::Cold
    };
    write(
        council,
        RaftRequest::Move(Box::new(crate::moves::MoveChange::Request {
            replica: crate::moves::Replica {
                app: app_id.clone(),
                ordinal: 0,
            },
            source: NodeId::new(source),
            target: NodeId::new(target),
            mode,
            requested_by: "alice".into(),
            cause: crate::moves::MoveCause::Operator,
            // A restore pulls nothing from a node, so its admission
            // reads no transport; a cold move's needs node certificates.
            transport: if restore.is_some() {
                crate::moves::VolumeTransport::Unauthenticated
            } else {
                crate::moves::VolumeTransport::NodeCertificates
            },
            at_unix_ms: 1,
            council_id: "c1".into(),
            restore: restore.map(Box::new),
        })),
    )
    .await;
}

fn restore_source(app_id: &AppId) -> crate::moves::RestoreSource {
    crate::moves::RestoreSource {
        from: "s3://cluster-backups/snapshots".into(),
        archives: vec![crate::moves::RestoreArchive {
            volume: "/data".into(),
            manifest: format!(
                "{}/{}/data/manifests/1-x.json",
                app_id.namespace, app_id.name
            ),
            size_bytes: None,
        }],
        failure: None,
        home_off: None,
        app_stopped: false,
        writer_lease_until_unix_ms: None,
    }
}

/// Which replicas `listing` names, as `namespace/app`, sorted.
fn moved(listing: &crate::moves::MoveListing) -> Vec<String> {
    let mut apps: Vec<String> = listing
        .moves
        .iter()
        .map(|record| {
            format!(
                "{}/{}",
                record.replica.app.namespace, record.replica.app.name
            )
        })
        .collect();
    apps.sort();
    apps
}

/// `GET /v1/moves` answers a scoped caller with the moves of the apps in
/// its scope, and leaves a restore's object store and archive keys out of
/// them: those name the cluster's backup store. An unscoped caller reads
/// every move whole, as before.
#[tokio::test]
async fn a_scoped_token_lists_only_its_own_apps_moves() {
    let council = seeded_council("scoped-moves").await;
    for (name, namespace) in [("web", "team-a"), ("worker", "team-a"), ("web", "team-b")] {
        let app_id = place_app(&council, name, namespace, VOLUME_APP, "a").await;
        request_move(&council, &app_id, "a", "b", None).await;
    }
    for namespace in ["team-a", "team-b"] {
        let app_id = place_app(&council, "db", namespace, VOLUME_APP, "a").await;
        write(
            &council,
            RaftRequest::AppStop {
                app_id: app_id.clone(),
            },
        )
        .await;
        request_move(&council, &app_id, "a", "c", Some(restore_source(&app_id))).await;
    }
    // A cancelled restore's reason is a node's or an operator's words.
    let cancelled = council
        .read_desired(|desired| {
            desired
                .moves
                .records
                .values()
                .find(|record| record.replica.app == AppId::new("db", "team-a"))
                .map(|record| record.id)
        })
        .await
        .unwrap();
    write(
        &council,
        RaftRequest::Move(Box::new(crate::moves::MoveChange::Cancel {
            id: cancelled,
            reason: "could not list s3://cluster-backups/snapshots".into(),
            at_unix_ms: 2,
        })),
    )
    .await;
    let app = council_router(&council);

    let whole: crate::moves::MoveListing = get_as(&app, unscoped(), "/v1/moves").await;
    assert!(
        whole
            .moves
            .iter()
            .any(|record| record.id == cancelled && record.reason.is_some()),
        "{whole:?}"
    );
    assert_eq!(
        moved(&whole),
        [
            "team-a/db",
            "team-a/web",
            "team-a/worker",
            "team-b/db",
            "team-b/web"
        ]
    );
    let restores: Vec<_> = whole
        .moves
        .iter()
        .filter_map(|record| record.restore.as_ref())
        .collect();
    assert_eq!(restores.len(), 2, "{whole:?}");
    assert!(
        restores
            .iter()
            .all(|restore| restore.from == "s3://cluster-backups/snapshots"),
        "{restores:?}"
    );

    let namespace: crate::moves::MoveListing = get_as(&app, team_a(), "/v1/moves").await;
    assert_eq!(
        moved(&namespace),
        ["team-a/db", "team-a/web", "team-a/worker"]
    );
    let text = serde_json::to_string(&namespace).unwrap();
    assert!(!text.contains("cluster-backups"), "{text}");
    assert!(!text.contains("manifests"), "{text}");
    // Its own restore is still listed as one, with who asked and where to.
    let restore = namespace
        .moves
        .iter()
        .find(|record| record.replica.app.name == "db")
        .unwrap();
    assert_eq!(restore.mode, crate::moves::MoveMode::Restore);
    assert_eq!(restore.restore, None);
    assert_eq!(restore.reason, None);
    assert_eq!(restore.phase, crate::moves::MovePhase::Cancelled);
    assert_eq!(restore.requested_by, "alice");
    assert_eq!(restore.target, NodeId::new("c"));
    assert_eq!(restore.volumes, ["/data"]);

    let own: crate::moves::MoveListing = get_as(&app, workload(), "/v1/moves").await;
    assert_eq!(moved(&own), ["team-a/web"]);

    council.raft().shutdown().await.unwrap();
}

const TEAM_A: &[(&str, &str)] = &[("namespace", "team-a")];
const TEAM_B: &[(&str, &str)] = &[("namespace", "team-b")];
const TEAM_A_FAST: &[(&str, &str)] = &[("namespace", "team-a"), ("le", "0.1")];
const TEAM_A_ALL: &[(&str, &str)] = &[("namespace", "team-a"), ("le", "+Inf")];
const TEAM_B_FAST: &[(&str, &str)] = &[("namespace", "team-b"), ("le", "0.1")];
const TEAM_B_ALL: &[(&str, &str)] = &[("namespace", "team-b"), ("le", "+Inf")];

/// One instance's stored samples, a minute apart: a latency histogram's
/// two buckets and its CPU throttling counters. `app` is the `app` label,
/// `namespace/name`.
fn instance_samples(
    app: &'static str,
    instance: &'static str,
    now: u64,
) -> Vec<LabelledSample<'static>> {
    let (plain, fast, all) = if app.starts_with("team-a/") {
        (TEAM_A, TEAM_A_FAST, TEAM_A_ALL)
    } else {
        (TEAM_B, TEAM_B_FAST, TEAM_B_ALL)
    };
    let mut samples = Vec::new();
    for labels in [fast, all] {
        for (at, value) in [(now - 70, 10.0), (now - 10, 20.0)] {
            samples.push((
                "http_request_duration_seconds_bucket",
                app,
                instance,
                labels,
                at,
                value,
            ));
        }
    }
    for (name, at, value) in [
        ("process_cpu_periods_total", now - 70, 1000.0),
        ("process_cpu_periods_total", now - 10, 1600.0),
        ("process_cpu_throttled_periods_total", now - 70, 100.0),
        ("process_cpu_throttled_periods_total", now - 10, 700.0),
    ] {
        samples.push((name, app, instance, plain, at, value));
    }
    samples
}

/// `namespace/app` of each entry, sorted, each once.
fn named<'a>(entries: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<String> {
    let names: BTreeSet<String> = entries
        .map(|(namespace, app)| format!("{namespace}/{app}"))
        .collect();
    names.into_iter().collect()
}

/// `GET /v1/diagnostics` answers a scoped caller with the CPU throttling
/// and latency of the instances in its scope, as `/v1/diagnostics/apps`
/// and `/v1/top` do, and the node's own evidence (its disks) as it stands.
#[tokio::test]
async fn a_scoped_token_reads_only_its_own_apps_throttling_and_latency() {
    let now = crate::mayo::types::Sample::now(0.0).timestamp;
    let mut samples = Vec::new();
    for (app, instance) in [
        ("team-a/web", "team-a__web-0"),
        ("team-a/worker", "team-a__worker-0"),
        ("team-b/web", "team-b__web-0"),
    ] {
        samples.extend(instance_samples(app, instance, now));
    }
    let (app, shutdown, _dir) = test_setup_with_labelled_metrics(&samples).await;
    // Throttling is reported only for apps with an instance on the node.
    for (name, namespace) in [("web", "team-a"), ("worker", "team-a"), ("web", "team-b")] {
        let manifest = format!("[app.{name}]\nimage = \"x:1\"\nnamespace = \"{namespace}\"\n");
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::post("/v1/apply")
                    .body(Body::from(manifest))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.into_body().collect().await.unwrap();
    }

    type Snapshot = crate::bun::diagnostics::LocalDiagnosticSnapshot;
    let seen = |snapshot: &Snapshot| {
        let throttling = snapshot.cpu_throttling.value().expect("throttling");
        let latency = snapshot.latency.value().expect("latency");
        (
            named(
                throttling
                    .iter()
                    .map(|row| (row.namespace.as_str(), row.app.as_str())),
            ),
            named(
                latency
                    .iter()
                    .map(|row| (row.namespace.as_str(), row.app.as_str())),
            ),
        )
    };
    let all = ["team-a/web", "team-a/worker", "team-b/web"].map(String::from);

    let whole: Snapshot = get_as(&app, unscoped(), "/v1/diagnostics").await;
    assert_eq!(seen(&whole), (all.to_vec(), all.to_vec()), "{whole:?}");

    let namespace: Snapshot = get_as(&app, team_a(), "/v1/diagnostics").await;
    assert_eq!(
        seen(&namespace),
        (all[..2].to_vec(), all[..2].to_vec()),
        "{namespace:?}"
    );
    // The node's own evidence isn't a tenant's, and stays.
    assert_eq!(namespace.node_id, whole.node_id);
    assert_eq!(namespace.certificates, whole.certificates);
    assert_eq!(namespace.backup, whole.backup);

    let own: Snapshot = get_as(&app, workload(), "/v1/diagnostics").await;
    assert_eq!(
        seen(&own),
        (all[..1].to_vec(), all[..1].to_vec()),
        "{own:?}"
    );

    shutdown.cancel();
}
