//! `POST /v1/addresses/move` and `/v1/addresses/{name}/delete` with an
//! agent token (#2109).

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::tests::{named_user_token, seeded_council, setup_with_auth_leases_events_and_council};
use super::*;
use crate::sesame::types::{ApiRole, TokenScope};

/// Moving or removing a failover address changes the cluster's front door,
/// a platform change: a person does it (maintainer, 13 December 2026). An
/// agent token, even one granted Admin, is refused with the command to
/// draft for its human, and no proposal is made.
#[tokio::test]
async fn an_agent_token_cannot_move_or_remove_an_address() {
    let council = seeded_council("address-agent").await;
    let (admin_token, admin) = named_user_token("operator", ApiRole::Admin);
    let mut agent =
        crate::sesame::token::create_token("holmes", ApiRole::Admin, TokenScope::default(), None)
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
    let post = |bearer: String, uri: &'static str, body: &'static str| {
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
    let (status, body) = post(
        admin,
        "/v1/apply",
        "[address.front]\nnetwork = \"192.168.1.50/24\"\nserves = \"ingress\"\n",
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    for (uri, body) in [
        ("/v1/addresses/move", r#"{"name":"front"}"#),
        ("/v1/addresses/front/delete", ""),
    ] {
        let (status, answer) = post(agent.plaintext.clone(), uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {answer}");
        assert!(answer.contains("a person"), "{uri}: {answer}");
        assert!(answer.contains("relish addresses"), "{uri}: {answer}");
    }
    let desired = council.desired_state().await;
    let front = &desired.addresses.records[&"front".parse().unwrap()];
    assert!(front.move_requested.is_none() && !front.removing);
    assert!(desired.proposals.proposals.is_empty());
}

/// An address on no ingress node's segment can't be held until a node on
/// that segment joins. `relish apply` writes it, since one may join later,
/// and says so as a warning; an address some node could hold gets none.
#[tokio::test]
async fn apply_warns_about_an_address_outside_every_nodes_segment() {
    let council = seeded_council("address-segment").await;
    let (admin_token, admin) = named_user_token("operator", ApiRole::Admin);
    {
        let mut contacts = council.address_contacts().lock().await;
        contacts.record(
            crate::meat::NodeId("wyse-1".into()),
            crate::address::types::HolderReport {
                interfaces: vec![crate::address::types::AddressNetworkOnInterface {
                    address: "192.168.1.11".parse().unwrap(),
                    prefix: 24,
                }],
                ..Default::default()
            },
            std::time::Instant::now(),
        );
    }
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin_token],
        None,
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let apply = |manifest: &'static str| {
        let app = app.clone();
        let admin = admin.clone();
        async move {
            let request = axum::http::Request::post("/v1/apply")
                .header("authorization", format!("Bearer {admin}"))
                .extension(axum::extract::ConnectInfo(
                    "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::from(manifest))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };

    let (status, body) =
        apply("[address.lost]\nnetwork = \"10.9.0.50/24\"\nserves = \"ingress\"\n").await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(
        body.contains(
            "warning: address.lost: 10.9.0.50/24 is outside every ingress node's network segment"
        ),
        "{body}"
    );
    let desired = council.desired_state().await;
    assert!(
        desired
            .addresses
            .records
            .contains_key(&"lost".parse().unwrap()),
        "a warning still writes the address"
    );

    let (status, body) =
        apply("[address.front]\nnetwork = \"192.168.1.50/24\"\nserves = \"ingress\"\n").await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(!body.contains("network segment"), "{body}");
}

/// The first address on a fresh cluster: nothing is declared, so renewals
/// take the leader's idle path, and the warning must still see where the
/// nodes are.
#[tokio::test]
async fn the_first_address_on_a_fresh_cluster_is_warned_about_when_off_segment() {
    let council = seeded_council("address-first").await;
    let (admin_token, admin) = named_user_token("operator", ApiRole::Admin);
    let service = "address-first-service-token".to_string();
    let (app, _shutdown) = setup_with_auth_leases_events_and_council(
        vec![admin_token],
        Some(service.clone()),
        crate::bun::readiness::ReadinessTracker::new(),
        crate::bun::capabilities::StaticCapabilities::default(),
        None,
        None,
        Some(Arc::clone(&council)),
    )
    .await;
    let post = |path: &'static str, bearer: Option<String>, body: String| {
        let app = app.clone();
        async move {
            let mut request = axum::http::Request::post(path)
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(
                    "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
                ));
            if let Some(bearer) = bearer {
                request = request.header("authorization", format!("Bearer {bearer}"));
            }
            let response = app
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    // An idle ingress node's renewal, on the 192.168.1.0/24 segment.
    let renewal = serde_json::json!({
        "node_id": "wyse-1",
        "report": { "interfaces": [{ "address": "192.168.1.11", "prefix": 24 }] }
    });
    let (status, body) = post("/v1/addresses/renew", Some(service), renewal.to_string()).await;
    assert!(status.is_success(), "{status}: {body}");

    let (status, body) = post(
        "/v1/apply",
        Some(admin),
        "[address.lost]\nnetwork = \"10.9.0.50/24\"\nserves = \"ingress\"\n".into(),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(
        body.contains(
            "warning: address.lost: 10.9.0.50/24 is outside every ingress node's network segment"
        ),
        "{body}"
    );
}
