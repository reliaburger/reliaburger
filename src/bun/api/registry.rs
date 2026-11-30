//! Image routes: the image list, and the Pickle registry's council
//! proposals and queries.

use super::*;

/// How long the leader may take to prove it leads before a registry proposal
/// or query answers 503. One heartbeat round its followers answer late must
/// not refuse a settled leader's registry read, as it did the lease routes
/// (#1009); 3 s matches them and leaves room inside the 10 s deadline.
const REGISTRY_LEADER_CONFIRMATION: std::time::Duration = std::time::Duration::from_secs(3);

/// Include request-body extraction in the control-operation deadline.
pub(super) async fn registry_proposal_deadline(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    match tokio::time::timeout(std::time::Duration::from_secs(10), next.run(request)).await {
        Ok(response) => response,
        Err(_) => (
            StatusCode::REQUEST_TIMEOUT,
            "registry proposal deadline exceeded",
        )
            .into_response(),
    }
}

/// A follower refuses instead of forwarding a request under its own identity.
pub(super) async fn registry_proposal_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(proposal): Json<crate::pickle::authority::RegistryProposal>,
) -> Response {
    if let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    if let Err(error) = proposal.compatibility.require_current() {
        return (StatusCode::CONFLICT, error.to_string()).into_response();
    }
    let Some(peer) = peer else {
        return (
            StatusCode::FORBIDDEN,
            "registry proposals require a TLS node certificate",
        )
            .into_response();
    };
    let Some(council) = &state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no registry council available",
        )
            .into_response();
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let security = council
            .security_state_confirmed(REGISTRY_LEADER_CONFIRMATION)
            .await
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?;
        let node_id = crate::sesame::renewal::validate_peer(&peer, &security)
            .map_err(|error| (StatusCode::FORBIDDEN, error.to_string()))?;
        let request = proposal
            .mutation
            .request_for_node(&node_id, crate::testkit::lease::now_unix_millis())
            .map_err(|error| (StatusCode::FORBIDDEN, error.to_string()))?;
        council
            .write(request)
            .await
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))
    })
    .await;
    match result {
        Ok(Ok(response @ crate::council::CouncilResponse::Refused { .. })) => {
            (StatusCode::CONFLICT, Json(response)).into_response()
        }
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => (StatusCode::GATEWAY_TIMEOUT, "registry proposal timed out").into_response(),
    }
}

pub(super) async fn registry_query_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(request): Json<crate::pickle::authority::RegistryQueryRequest>,
) -> Response {
    if let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    if let Err(error) = request.compatibility.require_current() {
        return (StatusCode::CONFLICT, error.to_string()).into_response();
    }
    let Some(peer) = peer else {
        return (
            StatusCode::FORBIDDEN,
            "registry queries require a TLS node certificate",
        )
            .into_response();
    };
    let Some(council) = &state.council else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let security = match council
        .security_state_confirmed(REGISTRY_LEADER_CONFIRMATION)
        .await
    {
        Ok(security) => security,
        Err(error) => return (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response(),
    };
    let node = match crate::sesame::renewal::validate_peer(&peer, &security) {
        Ok(node) => node,
        Err(error) => return (StatusCode::FORBIDDEN, error.to_string()).into_response(),
    };
    if crate::cluster::identity::raft_id_from_name(&node) != request.node_id {
        return (
            StatusCode::FORBIDDEN,
            "registry query does not belong to authenticated node",
        )
            .into_response();
    }
    let answer = request
        .query
        .answer(&council.desired_state().await, request.node_id);
    bounded_registry_query_response(answer).await
}

pub(super) async fn bounded_registry_query_response(
    answer: crate::pickle::authority::RegistryQueryResponse,
) -> Response {
    let encoded = tokio::task::spawn_blocking(move || serde_json::to_vec(&answer)).await;
    match encoded {
        Ok(Ok(bytes)) if bytes.len() <= crate::pickle::authority::MAX_REGISTRY_PROPOSAL_BYTES => (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            bytes,
        )
            .into_response(),
        Ok(Ok(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "registry query result exceeds the control-message limit",
        )
            .into_response(),
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `GET /v1/images` — list committed images using current cluster authority,
/// trimmed to the repositories the caller's token scope may pull.
pub(super) async fn images_handler(
    State(state): State<ApiState>,
    authority: Option<axum::Extension<crate::pickle::authority::RegistryReadAuthority>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
) -> Response {
    use crate::pickle::authority::{RegistryQuery, RegistryQueryResponse};
    let mut images = if let Some(authority) = authority {
        match authority
            .forwarder
            .query(
                state.council.as_ref(),
                authority.node_id,
                RegistryQuery::Images,
            )
            .await
        {
            Ok(RegistryQueryResponse::Images(images)) => images,
            Ok(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "invalid registry image-list response",
                )
                    .into_response();
            }
            Err(error) => {
                return (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response();
            }
        }
    } else if let Some(council) = &state.council {
        if let Err(error) = council
            .security_state_confirmed(REGISTRY_LEADER_CONFIRMATION)
            .await
        {
            return (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response();
        }
        council.manifest_catalog().await.images()
    } else if state.static_capabilities.cluster_mode {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "registry authority is unavailable",
        )
            .into_response();
    } else if let Some(catalog) = &state.pickle_catalog {
        catalog.read().await.images()
    } else {
        Vec::new()
    };
    // The registry refuses a scoped token another namespace's repositories;
    // listing them here would hand over their names, tags and digests anyway.
    images.retain(|image| {
        crate::pickle::registry_auth::check_repository_scope(
            auth.as_deref(),
            &image.repository,
            crate::pickle::registry_auth::RepositoryAccess::Read,
        )
        .is_ok()
    });
    // What each image's unpacked copies take on this node, by digest
    // (#2524): the image's own, or one of its platforms' when an app is
    // pinned to a platform (#2576). Only digests the caller may list. A
    // node that can't read its own store still lists images.
    let sizes = state
        .static_capabilities
        .diagnostics
        .image_store
        .unpacked_sizes()
        .await
        .unwrap_or_default();
    let listed = |digest: &String| {
        images.iter().any(|image| {
            image.digest == *digest
                || image
                    .platforms
                    .iter()
                    .any(|platform| platform.digest == *digest)
        })
    };
    let unpacked: std::collections::BTreeMap<&String, &u64> = sizes
        .by_digest
        .iter()
        .filter(|(digest, _)| listed(digest))
        .collect();
    // Digests with a copy unpacked before 0.3.5 that couldn't be measured,
    // so its size is unknown rather than none. A digest can be in both
    // maps: then its `unpacked` bytes count only its copies of known
    // size, a lower bound.
    let unknown: std::collections::BTreeSet<&String> = sizes
        .unknown
        .iter()
        .filter(|digest| listed(digest))
        .collect();
    Json(serde_json::json!({
        "images": images,
        "unpacked": unpacked,
        "unpacked_unknown": unknown,
    }))
    .into_response()
}
