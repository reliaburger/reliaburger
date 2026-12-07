//! The cluster's ACME state and settings (#1667).

use super::*;

/// `GET /v1/acme` — the cluster's ACME settings (roots reduced to a flag),
/// its account URL, and every `acme` host's certificate dates and failures.
/// No key material. Read from this node's replica.
pub(super) async fn acme_status_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::ReadOnly)
    {
        return resp;
    }
    let Some(council) = &state.council else {
        return Json(crate::wrapper::acme::status::AcmeStatus::default()).into_response();
    };
    let status = council
        .read_desired(|desired| {
            let routed = crate::wrapper::routing::acme_hosts(
                desired
                    .apps
                    .values()
                    .filter_map(|spec| spec.ingress.as_ref()),
            );
            crate::wrapper::acme::status::AcmeStatus::from_state(&desired.acme, &routed)
        })
        .await;
    Json(status).into_response()
}

/// `POST /v1/acme/settings` — replace the cluster's ACME settings (admin
/// only). A follower passes the request, with the caller's own credential,
/// to the leader. A new directory drops the account, and the leader makes
/// one with the new CA on its next tick.
pub(super) async fn acme_settings_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return resp;
    }
    let refuse = |status: StatusCode, error: String| {
        (status, Json(serde_json::json!({ "error": error }))).into_response()
    };
    let request: crate::wrapper::acme::status::AcmeSettingsRequest =
        match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return refuse(
                    StatusCode::BAD_REQUEST,
                    format!("invalid ACME settings: {error}"),
                );
            }
        };
    if let Err(error) = request.settings.validate() {
        return refuse(StatusCode::BAD_REQUEST, error);
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "ACME settings live in the cluster's council; this node is standalone".into(),
        );
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        "/v1/acme/settings",
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let change = crate::wrapper::acme::AcmeChange::Settings {
        settings: request.settings,
        seed: false,
    };
    match council
        .write(crate::council::types::RaftRequest::Acme(Box::new(change)))
        .await
    {
        Ok(crate::council::types::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => Json(serde_json::json!({ "status": "configured" })).into_response(),
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not update the cluster: {error}"),
        ),
    }
}
