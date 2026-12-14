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
