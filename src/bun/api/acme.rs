//! The cluster's ACME state and settings (#1667).

use super::*;

/// `GET /v1/acme` — the cluster's ACME settings (roots reduced to a flag),
/// its account URL, and every `acme` host's certificate dates and failures.
/// No key material. Read from this node's replica. A caller scoped to some
/// apps or namespaces reads the hosts its own apps route
/// ([`crate::wrapper::acme::status::AcmeStatus::for_hosts`]).
pub(super) async fn acme_status_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::ReadOnly)
    {
        return resp;
    }
    let Some(council) = &state.council else {
        return Json(crate::wrapper::acme::status::AcmeStatus::default()).into_response();
    };
    // A node with no Raft seat has no replica to read the routes from: the
    // leader answers for it (review M3).
    if !council.holds_security_state().await
        && !headers.contains_key(super::upgrade::UPGRADE_FORWARDED_HEADER)
    {
        return forward_status_to_leader(&state, council, directory.as_deref(), &headers).await;
    }
    // A scoped caller's answer is trimmed here, on the node that
    // authenticated it: a seatless node forwards the caller's own
    // credential, so the leader does the same for it.
    let scoped = auth
        .as_deref()
        .filter(|_| crate::sesame::auth::require_unscoped(auth.as_deref()).is_err())
        .cloned();
    let status = council
        .read_desired(move |desired| {
            let routed = crate::wrapper::routing::acme_hosts(
                desired
                    .apps
                    .values()
                    .filter_map(|spec| spec.ingress.as_ref()),
            );
            let status =
                crate::wrapper::acme::status::AcmeStatus::from_state(&desired.acme, &routed);
            let Some(caller) = &scoped else {
                return status;
            };
            let own = crate::wrapper::routing::acme_hosts(
                desired
                    .apps
                    .iter()
                    .filter(|(app, _)| {
                        crate::sesame::auth::authorize_scoped(
                            Some(caller),
                            &app.name,
                            &app.namespace,
                        )
                        .is_ok()
                    })
                    .filter_map(|(_, spec)| spec.ingress.as_ref()),
            );
            status.for_hosts(&own)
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
    // The audit record carries the old and new settings (review L6), and a
    // new directory, which reissues every host, is said out loud.
    let (previous, certificates) = council
        .read_desired(|desired| {
            (
                desired.acme.settings.clone(),
                desired.acme.certificates.len(),
            )
        })
        .await;
    let mut details = std::collections::BTreeMap::from([
        ("directory".to_string(), request.settings.directory.clone()),
        ("contact".to_string(), request.settings.contact.clone()),
    ]);
    if let Some(previous) = &previous {
        details.insert("previous_directory".to_string(), previous.directory.clone());
        details.insert("previous_contact".to_string(), previous.contact.clone());
    }
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        app: None,
        namespace: None,
        details,
    });
    let warning = previous
        .as_ref()
        .filter(|previous| previous.directory != request.settings.directory && certificates > 0)
        .map(|previous| {
            format!(
                "the ACME directory changes from {} to {}: the leader makes a new account and \
                 orders a new certificate for every one of the {certificates} host(s) from the \
                 new CA, replacing the ones served now",
                previous.directory, request.settings.directory
            )
        });
    if let Some(warning) = &warning {
        crate::diag!("acme: WARNING: {warning}");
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
        Ok(_) => {
            Json(serde_json::json!({ "status": "configured", "warning": warning })).into_response()
        }
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not update the cluster: {error}"),
        ),
    }
}

/// How long a forwarded `GET /v1/acme` may take.
const FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Ask the leader for `GET /v1/acme`, with the caller's own credential.
async fn forward_status_to_leader(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    directory: Option<&LeaderDirectory>,
    headers: &HeaderMap,
) -> Response {
    let leader_url = match super::upgrade::leader_base_url(state, council, directory, headers).await
    {
        Ok(url) => url,
        Err(refusal) => return refusal.into_response(),
    };
    let request = super::apply::mark_leader_forwarded(
        state
            .cluster_http
            .client()
            .get(format!("{leader_url}/v1/acme"))
            .header(super::upgrade::UPGRADE_FORWARDED_HEADER, "1"),
    );
    let request = crate::bun::api::copy_forwarded_auth(request, headers);
    let exchange = async {
        let response = request.send().await?;
        let status = response.status().as_u16();
        let body = response.bytes().await?;
        Ok::<_, reqwest::Error>((status, body))
    };
    match tokio::time::timeout(FORWARD_TIMEOUT, exchange).await {
        Ok(Ok((status, body))) => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut response = (status, body).into_response();
            response.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );
            response
        }
        Ok(Err(error)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": format!("could not ask the leader for the ACME state: {error}")
            })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({ "error": "the leader did not answer in time" })),
        )
            .into_response(),
    }
}
