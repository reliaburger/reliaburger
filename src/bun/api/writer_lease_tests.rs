//! `POST /v1/moves/writer-leases/renew` (#2114): who may renew, and what
//! the leader answers.

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::tests::{seeded_council, setup_with_auth_leases_events_and_council};
use super::*;

async fn renew(
    app: &axum::Router,
    bearer: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, String) {
    let mut request = axum::http::Request::post(crate::bun::writer_leases::RENEW_PATH)
        .header("content-type", "application/json")
        .extension(axum::extract::ConnectInfo(
            "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
        ));
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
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

/// Only a node, with the service token, renews a writer lease; a leader
/// answers each replica, and grants nothing to an app without a standby.
#[tokio::test]
async fn the_leader_refuses_a_lease_on_an_app_without_a_standby() {
    let council = seeded_council("writer-lease").await;
    let service = "writer-lease-service-token".to_string();
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        Vec::new(),
        Some(service.clone()),
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let renewal = serde_json::json!({
        "node_id": "node-1",
        "replicas": [{"replica": {"app": {"name": "db", "namespace": "default"}, "ordinal": 0}, "epoch": 0}],
        "recovery_epoch": 0,
    });

    let (status, body) = renew(&app, None, renewal.clone()).await;
    assert!(status.is_client_error(), "{status}: {body}");

    let (status, body) = renew(&app, Some(&service), renewal).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: crate::moves::writer_lease::WriterRenewAnswer =
        serde_json::from_str(&body).unwrap();
    assert!(answer.granted.is_empty(), "{body}");
    assert_eq!(answer.refused.len(), 1, "{body}");
    assert_eq!(
        answer.refused[0].refusal,
        crate::moves::writer_lease::WriterRefusal::NotProtected
    );
    // A refusal isn't a grant: the leader's silence for it still runs from
    // its takeover.
    let replica = answer.refused[0].replica.clone();
    let contacts = council.writer_contacts().lock().await;
    let later = std::time::Instant::now() + std::time::Duration::from_secs(5);
    assert!(contacts.silence(&replica, later) >= std::time::Duration::from_secs(5));
}

/// A renewal naming more replicas than any node runs is refused before the
/// leadership proof.
#[tokio::test]
async fn an_oversized_renewal_is_refused() {
    let council = seeded_council("writer-lease-size").await;
    let service = "writer-lease-size-token".to_string();
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        Vec::new(),
        Some(service.clone()),
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let replica = serde_json::json!({"replica": {"app": {"name": "db", "namespace": "default"}, "ordinal": 0}, "epoch": 0});
    let renewal = serde_json::json!({
        "node_id": "node-1",
        "replicas": vec![replica; 4097],
        "recovery_epoch": 0,
    });
    let (status, body) = renew(&app, Some(&service), renewal).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// #3294: the answer names the leader's council recovery epoch, and a
/// leader whose council is older than one the node has heard from refuses
/// every replica: an operator replaced its council with a recovery.
#[tokio::test]
async fn a_leader_refuses_a_node_that_has_heard_from_a_newer_council() {
    let council = seeded_council("writer-lease-older-council").await;
    let service = "writer-lease-older-council-token".to_string();
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        Vec::new(),
        Some(service.clone()),
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let leader_epoch = council.read_desired(|desired| desired.recovery_epoch).await;
    let renewal = serde_json::json!({
        "node_id": "node-1",
        "replicas": [{"replica": {"app": {"name": "db", "namespace": "default"}, "ordinal": 0}, "epoch": 0}],
        "recovery_epoch": leader_epoch + 1,
    });
    let (status, body) = renew(&app, Some(&service), renewal).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: crate::moves::writer_lease::WriterRenewAnswer =
        serde_json::from_str(&body).unwrap();
    assert_eq!(answer.recovery_epoch, leader_epoch, "{body}");
    assert!(answer.granted.is_empty(), "{body}");
    assert_eq!(
        answer.refused[0].refusal,
        crate::moves::writer_lease::WriterRefusal::OlderCouncil {
            leader: leader_epoch,
            seen: leader_epoch + 1,
        }
    );
    assert!(body.contains("\"reason\":\"older_council\""), "{body}");
}
