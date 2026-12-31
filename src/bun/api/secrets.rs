//! Secret encryption routes: the public keys and key rotation, for the
//! cluster or one namespace (F05 I4).

use super::*;

/// `?namespace=` on the public-key route.
#[derive(Debug, serde::Deserialize)]
pub(super) struct PublicKeyQuery {
    namespace: Option<String>,
}

/// The audit details naming a rotation's scope.
fn scope_details(
    scope: &crate::sesame::types::AgeKeyScope,
) -> std::collections::BTreeMap<String, String> {
    match scope {
        crate::sesame::types::AgeKeyScope::ClusterWide => {
            std::collections::BTreeMap::from([("scope".to_string(), "cluster".to_string())])
        }
        crate::sesame::types::AgeKeyScope::Namespace(namespace) => {
            std::collections::BTreeMap::from([
                ("scope".to_string(), "namespace".to_string()),
                ("namespace".to_string(), namespace.clone()),
            ])
        }
    }
}

/// How a message names a rotation's scope.
fn scope_label(scope: &crate::sesame::types::AgeKeyScope) -> String {
    match scope {
        crate::sesame::types::AgeKeyScope::ClusterWide => "cluster".to_string(),
        crate::sesame::types::AgeKeyScope::Namespace(namespace) => {
            format!("namespace {namespace}")
        }
    }
}

/// Read the active public encryption recipient: the cluster's, or with
/// `?namespace=` that namespace's own.
///
/// A node answers from its own applied state when it holds the key. For a
/// namespace key it doesn't hold, only the leader knows whether the
/// namespace is still waiting for one: a follower that hasn't applied the
/// namespace's commit yet would call it a namespace that never opted in
/// (#3389). So a follower asks the leader, as the caller, and passes its
/// answer on.
///
/// Publishing a recipient grants no decryption authority. Scoped read-only
/// users may encrypt new values without gaining access to any private key.
/// A token scoped to other namespaces still can't ask about this one.
pub(super) async fn secret_public_key_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    Query(query): Query<PublicKeyQuery>,
) -> Response {
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::ReadOnly)
    {
        return response;
    }
    if let (Some(namespace), Some(auth)) = (&query.namespace, auth.as_deref())
        && auth
            .scoped_namespaces
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(namespace))
    {
        return crate::sesame::auth::scope_refusal(format!(
            "this token is not scoped to namespace {namespace}"
        ));
    }
    let Some(council) = &state.council else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no council available").into_response();
    };
    let scope = match &query.namespace {
        Some(namespace) => crate::sesame::types::AgeKeyScope::Namespace(namespace.clone()),
        None => crate::sesame::types::AgeKeyScope::ClusterWide,
    };
    let security = council.security_state().await;
    if let Some(keypair) = security
        .age_keypairs
        .iter()
        .filter(|key| key.scope == scope && !key.read_only)
        .max_by_key(|key| key.generation)
    {
        return Json(crate::sesame::types::SecretPublicKey {
            public_key: keypair.public_key.clone(),
            generation: keypair.generation,
        })
        .into_response();
    }
    let Some(namespace) = &query.namespace else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no active cluster encryption key available",
        )
            .into_response();
    };
    if !confirmed_lease_leader(council).await {
        if headers.contains_key(LEADER_FORWARDED_HEADER) {
            return NoLeaderRoute::AlreadyForwarded.into_response();
        }
        return public_key_from_leader(&state, council, directory.as_deref(), &headers, namespace)
            .await;
    }
    let opted_in = council
        .read_desired(|state| {
            state
                .namespaces
                .get(namespace)
                .is_some_and(|spec| spec.secret_key)
        })
        .await;
    if opted_in {
        // The leader creates an opted-in namespace's first key within a few
        // seconds of its commit: until then, say to retry (#3389).
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": format!(
                    "namespace {namespace}'s secret key isn't ready yet; retry in a few \
                     seconds, once the leader has created it"
                ),
                "code": crate::sesame::types::SECRET_KEY_NOT_READY,
            })),
        )
            .into_response();
    }
    (
        StatusCode::NOT_FOUND,
        format!(
            "namespace {namespace} has no secret key of its own: its values use the \
             cluster key, unless [namespace.{namespace}] sets secret_key = true"
        ),
    )
        .into_response()
}

/// How long a follower waits for the leader's public-key answer.
const PUBLIC_KEY_FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Ask the leader for `namespace`'s public key with the caller's own
/// credential, so the leader repeats every check, and pass its status and
/// body on unchanged.
async fn public_key_from_leader(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    directory: Option<&LeaderDirectory>,
    headers: &HeaderMap,
    namespace: &str,
) -> Response {
    let leader_url = match super::upgrade::leader_base_url(state, council, directory, headers).await
    {
        Ok(url) => url,
        Err(refusal) => return refusal.into_response(),
    };
    let request = mark_leader_forwarded(
        state
            .cluster_http
            .client()
            .get(format!("{leader_url}/v1/secret/public-key"))
            .query(&[("namespace", namespace)]),
    );
    let request = copy_forwarded_auth(request, headers);
    let exchange = async {
        let response = request.send().await?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .cloned();
        let body = response.bytes().await?;
        Ok::<_, reqwest::Error>((status, content_type, body))
    };
    match tokio::time::timeout(PUBLIC_KEY_FORWARD_TIMEOUT, exchange).await {
        Ok(Ok((status, content_type, body))) => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut response = (status, body).into_response();
            if let Some(value) = content_type
                .and_then(|value| axum::http::HeaderValue::from_bytes(value.as_bytes()).ok())
            {
                response
                    .headers_mut()
                    .insert(axum::http::header::CONTENT_TYPE, value);
            }
            response
        }
        Ok(Err(error)) => unavailable_response(format!(
            "could not ask the leader for namespace {namespace}'s public key: {error}"
        )),
        Err(_) => unavailable_response(format!(
            "the leader did not answer for namespace {namespace}'s public key in time"
        )),
    }
}

/// Rotate or finalise a secret encryption key via Raft: the cluster's, or
/// with `namespace` that namespace's own.
pub(super) async fn secret_rotate_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    // AUTH4: rotating the cluster's secret-encryption keys is user-admin
    // work, not something the service principal should ever do.
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    // F05 I4 (decision 4): a namespace's key too stays with unscoped
    // Admins; an Admin scoped to that namespace can't rotate it.
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::SecretWrite,
    )
    .await
    {
        return response;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RotateRequest {
        #[serde(default)]
        finalize: bool,
        #[serde(default)]
        namespace: Option<String>,
    }

    // A malformed body must not silently become a (non-finalise) rotation —
    // that mutates cluster key state on a typo (PKI8). An empty body keeps the
    // convenient default; anything present must parse.
    let req: RotateRequest = if body.trim().is_empty() {
        RotateRequest {
            finalize: false,
            namespace: None,
        }
    } else {
        match serde_json::from_str(&body) {
            Ok(req) => req,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": format!("invalid rotate request: {e}") })),
                )
                    .into_response();
            }
        }
    };

    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };

    // Only the leader can write the new key (#2701). A follower forwards
    // the request with the caller's own credential, so the leader repeats
    // every check above, and the namespace check below too, against its
    // own state rather than this node's replica, which can lag.
    if let Some(council) = crate::bun::leadership::council_to_forward_to(&state).await {
        return crate::bun::batch::forward_to_leader(
            &state,
            council,
            "/v1/secret/rotate",
            body,
            &headers,
        )
        .await;
    }

    let scope = match &req.namespace {
        Some(namespace) => crate::sesame::types::AgeKeyScope::Namespace(namespace.clone()),
        None => crate::sesame::types::AgeKeyScope::ClusterWide,
    };
    // A namespace gets its first key by opting in, which also re-seals its
    // values; rotating can't stand in for that.
    if let Some(namespace) = &req.namespace
        && !council.security_state().await.has_namespace_key(namespace)
    {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!(
                    "namespace {namespace} has no secret key to rotate: set secret_key = true \
                     in [namespace.{namespace}] and apply it first"
                )
            })),
        )
            .into_response();
    }
    let label = scope_label(&scope);

    if req.finalize {
        match council
            .write(crate::council::RaftRequest::FinalizeSecretRotation {
                scope: scope.clone(),
            })
            .await
        {
            // Verify-before-retire (PKI8): the state machine refuses to
            // drop the old key while any stored secret is still sealed
            // under it, and names the offenders.
            Ok(crate::council::types::CouncilResponse::Refused { reason }) => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": reason })),
            )
                .into_response(),
            Ok(_) => {
                record_caller_audit(
                    &state,
                    auth.as_deref(),
                    crate::bun::events::EventKind::Secret,
                    "secret.rotation_finalised",
                    scope_details(&scope),
                    format!("{label} secret rotation finalised; old keys retired"),
                )
                .await;
                Json(serde_json::json!({
                    "message": format!("{label} secret rotation finalised, old keys removed")
                }))
                .into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response(),
        }
    } else {
        // Generate a new age keypair
        let ikm = match council.wrapping_ikm() {
            Some(ikm) => ikm,
            None => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({ "error": "no wrapping IKM" })),
                )
                    .into_response();
            }
        };

        let security_state = council.security_state().await;
        let current_gen = security_state
            .age_keypairs
            .iter()
            .filter(|kp| kp.scope == scope)
            .map(|kp| kp.generation)
            .max()
            .unwrap_or(0);

        let new_gen = current_gen + 1;
        let (new_keypair, _identity) =
            match crate::sesame::secret::generate_age_keypair(scope.clone(), ikm, new_gen) {
                Ok(pair) => pair,
                Err(e) => {
                    return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("keypair generation failed: {e}") })),
                )
                    .into_response();
                }
            };

        let new_pubkey = new_keypair.public_key.clone();

        match council
            .write(crate::council::RaftRequest::RotateSecretKey {
                scope: scope.clone(),
                new_keypair,
                resealed: Vec::new(),
            })
            .await
        {
            // One rotation at a time (PKI8): an un-finalised rotation
            // must be finalised (or re-encrypted then finalised) first.
            Ok(crate::council::types::CouncilResponse::Refused { reason }) => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": reason })),
            )
                .into_response(),
            Ok(_) => {
                let mut details = scope_details(&scope);
                details.insert("generation".to_string(), new_gen.to_string());
                record_caller_audit(
                    &state,
                    auth.as_deref(),
                    crate::bun::events::EventKind::Secret,
                    "secret.rotated",
                    details,
                    format!("{label} secret key rotated to generation {new_gen}"),
                )
                .await;
                Json(serde_json::json!({
                    "message": format!("{label} secret key rotated to generation {new_gen}"),
                    "new_public_key": new_pubkey,
                }))
                .into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response(),
        }
    }
}
