//! `GET /v1/resilience` (#631): what losing a node would do to every app.
//!
//! The leader's scheduler answers it, from the capacity and placements it
//! plans with, so a follower forwards the read. It's a forecast: nothing is
//! reserved, committed or moved by asking.

use super::*;

fn refuse(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

/// `GET /v1/resilience`: the leader's resilience assessment. It names every
/// app and node, so it needs an unscoped token, as `relish nodes` does.
pub(super) async fn resilience_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    capacity: Option<axum::Extension<crate::cluster::capacity::CapacityAdmission>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::ReadOnly)
    {
        return response;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if state.council.is_none() {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "a resilience assessment needs a cluster; this node is standalone",
        );
    }
    if let Some(leader) = crate::bun::leadership::council_to_forward_to(&state).await {
        if headers.contains_key(super::upgrade::UPGRADE_FORWARDED_HEADER) {
            return refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "this node was named the leader but isn't; retry once the election settles",
            );
        }
        return crate::bun::batch::forward_get_to_leader(
            &state,
            leader,
            "/v1/resilience",
            &headers,
        )
        .await;
    }
    let Some(capacity) = capacity else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "this node runs no scheduler",
        );
    };
    match capacity.resilience().await {
        Ok(assessment) => Json(assessment).into_response(),
        Err(error) => refuse(StatusCode::SERVICE_UNAVAILABLE, error.to_string()),
    }
}
