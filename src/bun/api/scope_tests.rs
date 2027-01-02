//! What a scoped token reads from the cluster-wide status routes: `GET
//! /v1/moves`, `/v1/diagnostics`, `/v1/gitops` and `/v1/acme`.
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

async fn gitops_write(council: &crate::council::CouncilNode, change: RaftRequest) {
    let term = council.metrics().borrow().current_term;
    write(
        council,
        RaftRequest::GitOpsWrite {
            term,
            change: Box::new(change),
        },
    )
    .await;
}

fn commit(message: &str) -> crate::lettuce::types::CommitInfo {
    crate::lettuce::types::CommitInfo {
        sha: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".into(),
        message: message.into(),
        author: "bob".into(),
        timestamp: 5,
        signature: crate::lettuce::types::SignatureStatus::NotChecked,
    }
}

/// A council whose GitOps syncs one repository for `team-a` and `team-b`,
/// and whose last sync failed on a `team-b` file.
async fn gitops_council(tag: &str) -> Arc<crate::council::CouncilNode> {
    use crate::lettuce::types::{
        GitOpsConfig, StoredGitOpsConfig, SyncHistoryEntry, SyncPhase, SyncResult, SyncState,
    };
    let council = seeded_council(tag).await;
    let config: GitOpsConfig =
        toml::from_str("repo = \"https://git.example.com/platform/cluster.git\"\n").unwrap();
    write(
        &council,
        RaftRequest::GitOpsConfigSet {
            config: Some(Box::new(StoredGitOpsConfig::seal(&config, None).unwrap())),
            seed: false,
        },
    )
    .await;
    for (name, namespace) in [("web", "team-a"), ("worker", "team-a"), ("web", "team-b")] {
        gitops_write(
            &council,
            RaftRequest::AppSpec {
                app_id: AppId::new(name, namespace),
                spec: Box::new(toml::from_str("image = \"x:1\"\n").unwrap()),
            },
        )
        .await;
    }
    for namespace in ["team-a", "team-b"] {
        gitops_write(
            &council,
            RaftRequest::NamespaceSpec {
                name: namespace.into(),
                spec: Box::new(toml::from_str("cpu = \"1000m\"").unwrap()),
            },
        )
        .await;
    }
    gitops_write(
        &council,
        RaftRequest::PermissionSpec {
            name: "team-b-deployers".into(),
            spec: Box::new(crate::config::PermissionSpec {
                actions: vec!["deploy".into()],
                apps: vec![],
                namespaces: None,
            }),
        },
    )
    .await;
    let failed = commit("team-b: rotate the billing database password");
    write(
        &council,
        RaftRequest::GitOpsSyncUpdate(Box::new(SyncState {
            last_applied_commit: Some(commit("team-b: add billing")),
            last_fetched_commit: Some(failed.clone()),
            phase: SyncPhase::Error,
            last_sync_at: Some(10),
            last_attempt_at: Some(20),
            consecutive_failures: 2,
            last_error: Some("team-b/billing.toml: unknown field".into()),
            file_errors: std::collections::HashMap::from([(
                "team-b/billing.toml".to_string(),
                "unknown field".to_string(),
            )]),
            history: std::collections::VecDeque::from([SyncHistoryEntry {
                commit: failed,
                timestamp: 20,
                duration_ms: 3,
                result: SyncResult::Failure {
                    error: "team-b/billing.toml: unknown field".into(),
                },
                diff_summary: None,
            }]),
            coordinator_node_id: Some("node-1".into()),
            warnings: vec!["app team-b/web: env API_TOKEN looks like a secret".into()],
            ..SyncState::default()
        })),
    )
    .await;
    council
}

/// `GET /v1/gitops` answers a scoped caller with the sync's status and the
/// apps and namespaces GitOps owns inside its scope. The repository, the
/// permission and policy names, and the sync's free text (commit messages,
/// errors, per-file errors, warnings, history), which can name any tenant,
/// are left out. An unscoped caller reads it whole, as before.
#[tokio::test]
async fn a_scoped_token_reads_gitops_status_without_the_clusters_parts() {
    use crate::lettuce::types::{GitOpsStatus, SyncPhase};
    let council = gitops_council("scoped-gitops").await;
    let app = council_router(&council);
    let apps = |status: &GitOpsStatus| {
        named(
            status
                .owned
                .apps
                .iter()
                .map(|app| (app.namespace.as_str(), app.name.as_str())),
        )
    };

    let whole: GitOpsStatus = get_as(&app, unscoped(), "/v1/gitops").await;
    assert_eq!(
        whole.config.as_ref().map(|config| config.repo.as_str()),
        Some("https://git.example.com/platform/cluster.git")
    );
    assert_eq!(apps(&whole), ["team-a/web", "team-a/worker", "team-b/web"]);
    assert_eq!(
        whole.owned.namespaces,
        BTreeSet::from(["team-a".to_string(), "team-b".to_string()])
    );
    assert!(whole.owned.permissions.contains("team-b-deployers"));
    let sync = whole.sync.as_ref().unwrap();
    assert_eq!(sync.history.len(), 1);
    assert_eq!(sync.file_errors.len(), 1);
    assert_eq!(sync.warnings.len(), 1);
    assert!(sync.last_error.is_some() && sync.last_applied_commit.is_some());

    for (caller, owned_apps, owned_namespaces) in [
        (
            team_a(),
            vec!["team-a/web", "team-a/worker"],
            vec!["team-a"],
        ),
        (workload(), vec!["team-a/web"], vec![]),
    ] {
        let name = caller.token_name.clone();
        let scoped: GitOpsStatus = get_as(&app, caller, "/v1/gitops").await;
        let text = serde_json::to_string(&scoped).unwrap();
        assert!(!text.contains("git.example.com"), "{name}: {text}");
        assert!(!text.contains("team-b"), "{name}: {text}");
        assert!(!text.contains("billing"), "{name}: {text}");
        assert_eq!(apps(&scoped), owned_apps, "{name}");
        assert_eq!(
            scoped.owned.namespaces,
            owned_namespaces.into_iter().map(String::from).collect(),
            "{name}"
        );
        // The sync's own status is anyone's to read.
        let sync = scoped.sync.as_ref().unwrap();
        assert_eq!(sync.phase, SyncPhase::Error, "{name}");
        assert_eq!(sync.consecutive_failures, 2, "{name}");
        assert_eq!(sync.last_sync_at, Some(10), "{name}");
        assert_eq!(sync.last_attempt_at, Some(20), "{name}");
        assert_eq!(sync.coordinator_node_id.as_deref(), Some("node-1"));
    }

    council.raft().shutdown().await.unwrap();
}

/// A router over `council` that knows `tokens`, for callers that log in.
async fn council_router_with_tokens(
    council: &Arc<crate::council::CouncilNode>,
    tokens: Vec<crate::sesame::types::ApiToken>,
) -> Router {
    let (cmd_tx, _cmd_rx) = mpsc::channel(8);
    let store = crate::sesame::auth::new_token_store();
    *store.write().await = tokens;
    router(
        cmd_tx,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(council)),
        Some(store),
        None,
        None,
        None,
        None,
        0,
        None,
    )
}

async fn get_with(app: &Router, uri: &str, header: (&str, String)) -> (StatusCode, String) {
    let request = axum::http::Request::get(uri)
        .header(header.0, header.1)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// The dashboard's GitOps page and the cluster summary's GitOps section
/// read the same sync state as `GET /v1/gitops`, so they keep the same
/// rule. A scoped token's browser session sees the sync's phase and no
/// commit message, error or history; its summary says the section needs an
/// unscoped token. An unscoped token sees both whole.
#[tokio::test]
async fn a_scoped_session_and_summary_show_none_of_the_repositorys_words() {
    use crate::bun::summary::{ClusterSummary, Source};
    let council = gitops_council("scoped-gitops-page").await;
    let scope = crate::sesame::types::TokenScope {
        apps: None,
        namespaces: Some(vec!["team-a".to_string()]),
    };
    let scoped = crate::sesame::token::create_token(
        "team-a-viewer",
        crate::sesame::types::ApiRole::ReadOnly,
        scope,
        None,
    )
    .unwrap();
    let operator = crate::sesame::token::create_token(
        "operator",
        crate::sesame::types::ApiRole::ReadOnly,
        crate::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap();
    let app = council_router_with_tokens(&council, vec![scoped.token, operator.token]).await;
    let bearer = |token: &str| ("authorization", format!("Bearer {token}"));

    // The scoped token logs in, as a browser does, and reads the page.
    let login = app
        .clone()
        .oneshot(
            axum::http::Request::post("/ui/session")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={}", scoped.plaintext)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    let cookie = login.headers().get("set-cookie").unwrap().to_str().unwrap();
    let session = crate::sesame::session::session_id_from_cookie_header(cookie)
        .unwrap()
        .to_string();
    for caller in [
        ("cookie", format!("rb_session={session}")),
        bearer(&scoped.plaintext),
    ] {
        let (status, page) = get_with(&app, "/ui/gitops", caller).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(!page.contains("billing"), "{page}");
        assert!(!page.contains("team-b"), "{page}");
        assert!(!page.contains("4b825dc"), "{page}");
        assert!(page.contains("not visible to a scoped token"), "{page}");
        // It doesn't claim there is nothing to show.
        assert!(!page.contains("no commit applied yet"), "{page}");
        assert!(!page.contains("no syncs recorded yet"), "{page}");
        assert!(page.contains("Failures: <strong>2</strong>"), "{page}");
    }
    let (status, page) = get_with(&app, "/ui/gitops", bearer(&operator.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("team-b: add billing"), "{page}");
    assert!(page.contains("unknown field"), "{page}");

    let (status, body) = get_with(&app, "/v1/cluster/summary", bearer(&scoped.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("4b825dc"), "{body}");
    assert!(!body.contains("billing"), "{body}");
    let summary: ClusterSummary = serde_json::from_str(&body).unwrap();
    assert!(summary.scoped);
    assert_eq!(summary.gitops.source, Source::Missing);
    assert_eq!(
        summary.gitops.reason.as_deref(),
        Some("GitOps needs an unscoped token")
    );

    let (status, body) = get_with(&app, "/v1/cluster/summary", bearer(&operator.plaintext)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary: ClusterSummary = serde_json::from_str(&body).unwrap();
    let gitops = summary.gitops.value.expect("the GitOps section");
    assert!(gitops.configured);
    assert_eq!(
        gitops.commit.as_deref(),
        Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904")
    );
    assert_eq!(
        gitops.error.as_deref(),
        Some("team-b/billing.toml: unknown field")
    );

    council.raft().shutdown().await.unwrap();
}

/// `GET /v1/acme` answers a scoped caller with the hosts its own apps
/// route and their certificates. The account (its contact email and URL)
/// and the CA's words about the whole cluster are left out. An unscoped
/// caller reads it whole, as before.
#[tokio::test]
async fn a_scoped_token_reads_only_its_own_apps_acme_hosts() {
    use crate::wrapper::acme::AcmeChange;
    use crate::wrapper::acme::state::{AcmeHostStatus, AcmeSettings, CaPause};
    use crate::wrapper::acme::status::AcmeStatus;

    let council = seeded_council("scoped-acme").await;
    let acme = |change: AcmeChange| RaftRequest::Acme(Box::new(change));
    write(
        &council,
        acme(AcmeChange::Settings {
            settings: AcmeSettings {
                directory: "https://acme.example.net/directory".into(),
                contact: "platform-oncall@example.com".into(),
                directory_roots_pem: None,
            },
            seed: true,
        }),
    )
    .await;
    for (name, namespace, host) in [
        ("web", "team-a", "shop.example.com"),
        ("worker", "team-a", "jobs.example.com"),
        ("web", "team-b", "billing.example.com"),
    ] {
        let spec =
            format!("image = \"x:1\"\nport = 8080\n[ingress]\nhost = \"{host}\"\ntls = \"acme\"\n");
        place_app(&council, name, namespace, &spec, "a").await;
        write(
            &council,
            acme(AcmeChange::Certificate {
                host: host.into(),
                certificate: crate::wrapper::acme::serving::stored_for_tests(host, 0, 90, &[1; 32]),
            }),
        )
        .await;
    }
    // A host no app routes any more belongs to no tenant.
    write(
        &council,
        acme(AcmeChange::Failed {
            host: "retired.example.com".into(),
            status: AcmeHostStatus {
                failures: 1,
                last_error: "connection refused".into(),
                last_failure_unix: 5,
                next_attempt_unix: 65,
            },
        }),
    )
    .await;
    write(
        &council,
        acme(AcmeChange::PauseCa {
            pause: Some(CaPause {
                until_unix: 4_000_000_000,
                reason: "too many certificates for billing.example.com".into(),
            }),
        }),
    )
    .await;
    let app = council_router(&council);
    let hosts = |status: &AcmeStatus| -> Vec<String> {
        status.hosts.iter().map(|host| host.host.clone()).collect()
    };

    let whole: AcmeStatus = get_as(&app, unscoped(), "/v1/acme").await;
    assert_eq!(
        hosts(&whole),
        [
            "billing.example.com",
            "jobs.example.com",
            "retired.example.com",
            "shop.example.com"
        ]
    );
    assert_eq!(
        whole.settings.as_ref().map(|view| view.contact.as_str()),
        Some("platform-oncall@example.com")
    );
    assert!(whole.ca_paused.is_some());

    for (caller, own_hosts) in [
        (team_a(), vec!["jobs.example.com", "shop.example.com"]),
        (workload(), vec!["shop.example.com"]),
    ] {
        let name = caller.token_name.clone();
        let scoped: AcmeStatus = get_as(&app, caller, "/v1/acme").await;
        let text = serde_json::to_string(&scoped).unwrap();
        assert!(!text.contains("platform-oncall"), "{name}: {text}");
        assert!(!text.contains("billing"), "{name}: {text}");
        assert!(!text.contains("retired"), "{name}: {text}");
        assert_eq!(hosts(&scoped), own_hosts, "{name}");
        assert!(
            scoped
                .hosts
                .iter()
                .all(|host| host.routed && host.certificate.is_some()),
            "{name}: {scoped:?}"
        );
    }

    council.raft().shutdown().await.unwrap();
}
