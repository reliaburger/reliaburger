//! Who set a cordon or a drain, as people read it (#656).
//!
//! The record used to hold the caller's principal id, `token:<sha256>`.
//! `relish nodes` and `relish drain status` printed the hash, and the
//! timeline's cordon events, whose messages go through the secret
//! redactor, read `set by token:[redacted]`. The record holds the token's
//! name, the one the audit trail prints as "by alice"; the audit record of
//! the request keeps the principal id.

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::tests::{named_user_token, seeded_council, setup_with_auth_leases_events_and_council};
use super::*;
use crate::bun::cluster_view::ClusterEvents;
use crate::bun::events::{EventKind, EventStore};
use crate::cluster::cordon::CordonReason;
use crate::cluster::orchestrate::{cordon_changes_since, record_cordon_events};
use crate::sesame::types::ApiRole;

async fn call(app: &Router, method: &str, uri: &str, bearer: &str, body: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert_eq!(status, StatusCode::OK, "{method} {uri}: {text}");
    text
}

#[tokio::test]
async fn a_cordon_and_a_drain_name_the_token_that_set_them_not_its_hash() {
    let (admin, alice) = named_user_token("alice", ApiRole::Admin);
    let council = seeded_council("set-by-name").await;
    let events = Arc::new(RwLock::new(EventStore::new()));
    let (app, shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        Some(Arc::clone(&events)),
        Some(council.clone()),
    )
    .await;
    // The leader's first look at the cordon record, before anything is set.
    let mut seen = None;
    let before = council.desired_state().await;
    assert!(cordon_changes_since(&mut seen, &before.cordons).is_empty());

    call(&app, "POST", "/v1/nodes/node-2/cordon", &alice, "").await;
    let drain = call(&app, "POST", "/v1/nodes/node-2/drain", &alice, "{}").await;

    let desired = council.desired_state().await;
    let marks = desired.cordons.of_node("node-2");

    // The timeline's cordon events, as the leader's loop records them and
    // `/v1/events` serves them.
    let changes = cordon_changes_since(&mut seen, &desired.cordons);
    record_cordon_events(&changes, Some(&events)).await;
    let body = call(&app, "GET", "/v1/events?limit=100", &alice, "").await;
    let view: ClusterEvents = serde_json::from_str(&body).unwrap();
    // As `relish timeline` shows each: the message goes through the secret
    // redactor on its way to the reader.
    let shown: Vec<(EventKind, String)> = view
        .events
        .iter()
        .map(|event| {
            let entry = crate::relish::agent::timeline::TimelineEntry::from_event(event);
            (event.kind, entry.message.lines().join(" "))
        })
        .collect();
    let cordons: Vec<&str> = shown
        .iter()
        .filter(|(kind, _)| *kind == EventKind::Cordon)
        .map(|(_, message)| message.as_str())
        .collect();
    assert_eq!(
        cordons,
        [
            "node-2 cordoned by an operator (set by alice): it takes no new work",
            "node-2 cordoned by a drain (set by alice): it takes no new work",
        ]
    );
    for (_, message) in &shown {
        assert!(!message.contains("[redacted]"), "{message}");
    }

    // The record: what every reader gets.
    assert_eq!(marks.len(), 2, "{marks:?}");
    for mark in &marks {
        assert_eq!(mark.set_by, "alice", "{:?}", mark.reason);
    }
    assert_eq!(desired.drains["node-2"].set_by, "alice");

    // `relish nodes`.
    let line = crate::relish::nodes_cmd::cordon_line("node-2", &marks);
    assert!(line.contains("an operator (set by alice at "), "{line}");
    assert!(line.contains("a drain (set by alice at "), "{line}");
    assert!(!line.contains("token:"), "{line}");

    // `relish drain status`.
    let status: crate::cluster::drain::DrainStatus = serde_json::from_str(&drain).unwrap();
    let rendered = crate::relish::drain_cmd::render_status(&status);
    assert!(rendered.contains("(started by alice"), "{rendered}");
    assert!(!rendered.contains("token:"), "{rendered}");

    // The audit record of each request still names the principal by id,
    // beside the same name, so the two can be joined.
    let requests: Vec<_> = view
        .events
        .iter()
        .filter(|event| event.kind == EventKind::Operation)
        .collect();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let principal = request.principal.as_deref().unwrap_or_default();
        assert!(principal.starts_with("token:"), "{principal}");
        assert_eq!(request.details["token_name"], "alice");
    }
    assert!(desired.cordons.holds("node-2", CordonReason::Operator));

    shutdown.cancel();
    council.shutdown().await.unwrap();
}
