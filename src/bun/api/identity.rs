//! Identity routes: the workload-identity JWKS and signer, API tokens
//! and join tokens.

use super::*;

/// JWKS endpoint: publishes the OIDC Ed25519 public keys for JWT
/// verification, the active one and any a rotation is retiring (#709).
pub(super) async fn identity_jwks_handler(State(state): State<ApiState>) -> Response {
    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };

    let security_state = council.security_state().await;
    match crate::sesame::oidc::jwks_for_state(&security_state, unix_now_secs()) {
        Some(jwks) => Json(jwks).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no OIDC signing config" })),
        )
            .into_response(),
    }
}

/// Seconds since the Unix epoch, zero for a clock before it.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// `POST /v1/images/sign` — attach an operator's detached image signature
/// (from `relish sign`) to a manifest via Raft. The body is a
/// [`crate::pickle::signing::SignatureSubmission`]; the private key never
/// reaches the cluster.
pub(super) async fn images_sign_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    body: String,
) -> Response {
    // AUTH4: a user-management route. The service principal must not sign
    // images, even though it can present the cluster token.
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    let submission: crate::pickle::signing::SignatureSubmission = match serde_json::from_str(&body)
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };

    match ask_agent(&state.cmd_tx, |response| AgentCommand::SignImage {
        submission,
        response,
    })
    .await
    {
        Ok(Ok(msg)) => Json(serde_json::json!({ "message": msg })).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "agent channel closed" })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Token management endpoints
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub(super) struct TokenListQuery {
    /// Answer from this node only, with this node's last-use times. Set on
    /// the fan-out's own requests so a peer never fans out again.
    #[serde(default)]
    local: bool,
}

/// List the cluster's API tokens: name, role, scope, times and when each was
/// last used. Never a secret or a hash.
///
/// The tokens come from Raft, the same on every node. Last use doesn't: each
/// node only knows the requests it authenticated, so the node asked merges
/// its own times with every live member's (the latest wins) and names any
/// member that didn't answer.
pub(super) async fn token_list_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Query(query): Query<TokenListQuery>,
) -> Response {
    // A peer's share is asked for by the node fan-out, which presents the
    // service token. That principal stays off user management (AUTH4), so
    // it may read only this node's answer, never start a cluster-wide one.
    let system_reads_local = query.local
        && auth
            .as_deref()
            .is_some_and(crate::sesame::auth::is_system_principal);
    if !system_reads_local {
        if let Err(resp) = crate::sesame::auth::authorize_user(
            auth.as_deref(),
            crate::sesame::types::ApiRole::Admin,
        ) {
            return resp;
        }
        if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
            return response;
        }
        if let Err(response) = enforce_cluster_permission(
            &state,
            auth.as_deref(),
            crate::config::PermissionAction::Admin,
        )
        .await
        {
            return response;
        }
    }
    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };

    let security_state = council.security_state().await;
    let last_used = state.token_last_used.read().await.clone();
    let unix_seconds = |at: std::time::SystemTime| {
        at.duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    };
    let tokens: Vec<crate::bun::cluster_view::TokenSummary> = security_state
        .api_tokens
        .iter()
        .map(|token| {
            let principal = crate::sesame::auth::token_principal_id(token);
            crate::bun::cluster_view::TokenSummary {
                name: token.name.clone(),
                role: token.role.to_string(),
                kind: token.kind,
                scope: token.scope.clone(),
                created_at: unix_seconds(token.created_at),
                expires_at: token.expires_at.map(unix_seconds),
                last_used: last_used.get(&principal).copied(),
                fault_grant: token.fault_grant.clone(),
                principal,
            }
        })
        .collect();

    let mut warnings = Vec::new();
    let tokens = if query.local {
        tokens
    } else {
        let (peers, failures) = fan_out_to_peers::<crate::bun::cluster_view::ClusterTokens>(
            &state,
            "/v1/token/list?local=true",
            CLUSTER_STATUS_TIMEOUT,
        )
        .await;
        warnings = failures;
        crate::bun::cluster_view::merge_token_last_used(
            tokens,
            peers.into_iter().map(|(_, view)| view.tokens).collect(),
        )
    };

    Json(crate::bun::cluster_view::ClusterTokens { tokens, warnings }).into_response()
}

/// Revoke an API token by name via Raft.
///
/// Only the leader writes, so a follower forwards the request with the
/// caller's own credential and the leader repeats every check. Either way the
/// token stops working on the node that answered before the caller hears
/// back; see [`drop_revoked_token`].
pub(super) async fn token_revoke_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RevokeRequest {
        name: String,
    }

    let req: RevokeRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };

    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };

    if let Some(council) = crate::bun::leadership::council_to_forward_to(&state).await {
        let answer = forward_token_write(
            &state,
            council,
            "/v1/token/revoke",
            body,
            &headers,
            "the leader didn't answer in time, so the revoke may or may not have committed; \
             revoking again is safe",
        )
        .await;
        if answer.status() != StatusCode::OK {
            return answer;
        }
        let message = drop_revoked_token(&state, council, &req.name).await;
        return Json(serde_json::json!({ "message": message })).into_response();
    }

    // An agent token's faults go with it (#2845): read whether it had the
    // grant before the revoke takes it out of the store.
    let had_fault_grant = council
        .security_state()
        .await
        .api_tokens
        .iter()
        .any(|token| token.name == req.name && token.fault_grant.is_some());
    match council
        .write(crate::council::RaftRequest::RevokeApiToken {
            name: req.name.clone(),
            now_unix_ms: crate::sesame::token::unix_millis(std::time::SystemTime::now()),
        })
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": reason })),
        )
            .into_response(),
        Ok(_) => {
            let mut message = drop_revoked_token(&state, council, &req.name).await;
            if had_fault_grant {
                message.push_str(
                    &clear_revoked_agents_faults(&state, auth.as_deref(), &headers, &req.name)
                        .await,
                );
            }
            record_caller_audit(
                &state,
                auth.as_deref(),
                crate::bun::events::EventKind::Token,
                "token.revoked",
                std::collections::BTreeMap::from([("token".to_string(), req.name.clone())]),
                format!("API token {} revoked", req.name),
            )
            .await;
            Json(serde_json::json!({ "message": message })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Clear every fault the revoked agent token `name` injected, on every
/// node, as the person revoking it (#2845), and say how that went. A node
/// that can't be reached keeps its copy until it expires, which an agent's
/// fault does within 15 minutes.
async fn clear_revoked_agents_faults(
    state: &ApiState,
    auth: Option<&crate::sesame::auth::AuthContext>,
    headers: &HeaderMap,
    name: &str,
) -> String {
    let params = std::collections::HashMap::from([("agent_token".to_string(), name.to_string())]);
    let answer = super::faults::clear_faults_in_scope(state, auth, headers, &params).await;
    if answer.status().is_success() {
        "; cleared the faults it injected".to_string()
    } else {
        format!(
            "; couldn't clear the faults it injected ({}): `relish fault list` shows them, and \
             they expire within 15 minutes",
            answer.status()
        )
    }
}

/// Create an API token and persist it via Raft.
///
/// The token is minted and hashed server-side and written to the
/// SecurityState in one step, so the stored hash always matches the plaintext
/// returned to the caller. The plaintext is shown once and never stored.
pub(super) async fn token_create_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    // AUTH4: the highest-value lateral-movement target. A stolen service
    // token must not be able to mint fresh user tokens.
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct CreateRequest {
        name: String,
        role: String,
        #[serde(default)]
        apps: Option<Vec<String>>,
        #[serde(default)]
        namespaces: Option<Vec<String>>,
        #[serde(default)]
        ttl_days: Option<u64>,
        /// A lifetime in seconds; an agent token's is 8 hours by default
        /// and at most 7 days (#1682).
        #[serde(default)]
        ttl_seconds: Option<u64>,
        /// An agent token: read-only unless the role is `deployer`, never
        /// `admin`, short-lived (#1682).
        #[serde(default)]
        agent: bool,
        /// An agent token's grant to inject and clear workload faults in
        /// its namespaces (#2845): needs `agent`, `deployer` and namespaces.
        #[serde(default)]
        faults: bool,
        /// No expiry, overriding the node's default lifetime.
        #[serde(default)]
        no_expiry: bool,
        /// Take over the `[permission]` spec already keyed by this name.
        #[serde(default)]
        inherit_permissions: bool,
        #[serde(default)]
        lease_id: Option<String>,
    }

    let req: CreateRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };

    // The internal service principal name is reserved: a user token minted with
    // it would match `SYSTEM_PRINCIPAL` and bypass scope confinement (AUTH4).
    if crate::sesame::auth::is_reserved_name(&req.name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("token name {:?} is reserved", req.name)
            })),
        )
            .into_response();
    }

    let role = match req.role.as_str() {
        "admin" => crate::sesame::types::ApiRole::Admin,
        "deployer" => crate::sesame::types::ApiRole::Deployer,
        "read-only" | "readonly" => crate::sesame::types::ApiRole::ReadOnly,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("unknown role: {other} (expected admin, deployer, or read-only)")
                })),
            )
                .into_response();
        }
    };

    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };

    // The nodes of a plaintext cluster with no master key have no service
    // token, and get in only while no credential exists anywhere. The first
    // API token would shut them out (#1248).
    if super::internal::credential_free_development_cluster(None, &state).await {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "refusing to create the first API token: this plaintext cluster has no \
                          master key, so its nodes have no service token, and once a token exists \
                          the API answers their calls (placement polls, rollout reports) with 401. \
                          Set [security] master_key_path to the same key on every node, restart \
                          them, then create the token"
            })),
        )
            .into_response();
    }

    let lease_owner = if req.lease_id.is_some() {
        let user =
            match authenticated_test_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin) {
                Ok(user) => user,
                Err(response) => return response,
            };
        if let Err(response) = crate::sesame::auth::require_unscoped(Some(user)) {
            return response;
        }
        if let Err(response) = test_operation_authorisation(&state, user) {
            return response;
        }
        if !crate::bun::leadership::leads(council).await {
            let answer = forward_test_lease_request(
                &state,
                council,
                reqwest::Method::POST,
                "/v1/token/create",
                &headers,
                Some(&req),
            )
            .await;
            return install_forwarded_token(&state, council, answer).await;
        }
        Some(user.principal_id.clone())
    } else {
        // The leader decides everything from here on, from its own state and
        // config: a follower's replica could miss a `[permission]` spec or
        // an existing name. It repeats the checks above with the caller's
        // credential, so forwarding grants nothing.
        if let Some(council) = crate::bun::leadership::council_to_forward_to(&state).await {
            let answer = forward_token_write(
                &state,
                council,
                "/v1/token/create",
                body,
                &headers,
                "the leader didn't answer in time; the token may have committed with its \
                 secret lost, so check `relish token list` before creating it again",
            )
            .await;
            return install_forwarded_token(&state, council, answer).await;
        }
        None
    };
    let lease = if let Some(lease_id) = &req.lease_id {
        let Some(lease) = find_test_lease(&state, lease_id).await else {
            return lease_error_response(crate::testkit::lease::LeaseError::NotFound);
        };
        if let Err(error) = lease.authorise_owner(
            lease_owner.as_deref().unwrap_or_default(),
            crate::testkit::lease::now_unix_millis(),
        ) {
            return lease_error_response(error);
        }
        Some(lease)
    } else {
        None
    };

    // Decision 3 (F05): `[permission]` specs are keyed by name, so a token
    // created under a name that has one would silently inherit it, as a
    // re-created token used to inherit its revoked namesake's. Inheriting
    // has to be asked for.
    if !req.inherit_permissions
        && council
            .desired_state()
            .await
            .permissions
            .contains_key(&req.name)
    {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!(
                    "a [permission.{name}] spec exists, and a token named {name:?} would \
                     inherit it; pass --inherit-permissions to accept that, or remove or \
                     re-apply the spec first",
                    name = req.name
                )
            })),
        )
            .into_response();
    }

    let scope = crate::sesame::types::TokenScope {
        apps: req.apps.clone(),
        namespaces: req.namespaces.clone(),
    };
    if let Some(refusal) = agent_token_refusal(
        &req.role,
        req.agent,
        req.ttl_days,
        req.ttl_seconds,
        req.no_expiry,
    )
    .or_else(|| fault_grant_refusal(&req.role, req.agent, req.faults, &scope))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": refusal })),
        )
            .into_response();
    }
    // The person minting the grant is its sponsor, named on every fault the
    // agent injects. A cluster with no token yet has nobody to name.
    let fault_grant = match (req.faults, auth.as_deref()) {
        (false, _) => None,
        (true, Some(sponsor)) => Some(crate::sesame::types::FaultGrant {
            sponsor: sponsor.token_name.clone(),
            sponsor_principal: sponsor.principal_id.clone(),
        }),
        (true, None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "a fault grant names the person who made it: create an admin \
                              token first and mint the agent's with it"
                })),
            )
                .into_response();
        }
    };
    let ttl_days = req.ttl_days;
    let ttl_seconds = req
        .ttl_seconds
        .or(req.agent.then_some(DEFAULT_AGENT_TOKEN_TTL_SECONDS));
    let mut expires_at = match ttl_days {
        _ if ttl_seconds.is_some() => ttl_seconds.and_then(|seconds| {
            std::time::SystemTime::now().checked_add(std::time::Duration::from_secs(seconds))
        }),
        Some(_) if req.no_expiry => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "ttl_days and no_expiry can't both be given"
                })),
            )
                .into_response();
        }
        None if req.no_expiry => None,
        // No lifetime asked for: this node's `[security.tokens]` default,
        // which Admin tokens are exempt from.
        None => state
            .static_capabilities
            .token_lifetime
            .default_expiry(role, std::time::SystemTime::now()),
        Some(days) => {
            let expiry = days
                .checked_mul(86_400)
                .filter(|seconds| *seconds > 0)
                .and_then(|seconds| {
                    std::time::SystemTime::now()
                        .checked_add(std::time::Duration::from_secs(seconds))
                });
            let Some(expiry) = expiry else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "ttl_days must be positive and produce a representable expiry"
                    })),
                )
                    .into_response();
            };
            Some(expiry)
        }
    };

    if let Some(lease) = &lease {
        let Some(bound) = std::time::UNIX_EPOCH
            .checked_add(std::time::Duration::from_millis(lease.expires_at_unix_ms))
        else {
            return lease_error_response(crate::testkit::lease::LeaseError::InvalidExpiry);
        };
        expires_at = Some(expires_at.map_or(bound, |expiry| expiry.min(bound)));
    }

    // Minting costs one SHA-256 (#912), so it runs inline: no blocking pool.
    let expires_unix = expires_at.map(unix_seconds);
    let created = match crate::sesame::token::create_token(&req.name, role, scope, expires_at) {
        Ok(mut created) => {
            if req.agent {
                created.token.kind = crate::sesame::types::TokenKind::Agent;
            }
            created.token.fault_grant = fault_grant.clone();
            created
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let token_hash = created.token.token_hash.clone();
    let request = match (lease, lease_owner) {
        (Some(lease), Some(owner_id)) => crate::council::RaftRequest::TestLeaseApiToken {
            lease_id: lease.lease_id,
            owner_id,
            observed_at_unix_ms: crate::testkit::lease::now_unix_millis(),
            token: Box::new(created.token),
        },
        _ => crate::council::RaftRequest::CreateApiToken(created.token),
    };
    if let Err(response) = write_lease_request(council, request).await {
        return response;
    }
    install_committed_token(&state, council, &token_hash).await;
    let mut details = std::collections::BTreeMap::from([
        ("token".to_string(), req.name.clone()),
        ("role".to_string(), req.role.clone()),
        (
            "kind".to_string(),
            if req.agent { "agent" } else { "human" }.to_string(),
        ),
    ]);
    if let Some(at) = expires_unix {
        details.insert("expires_at".to_string(), at.to_string());
    }
    if let Some(apps) = &req.apps {
        details.insert("apps".to_string(), apps.join(","));
    }
    if let Some(namespaces) = &req.namespaces {
        details.insert("namespaces".to_string(), namespaces.join(","));
    }
    if fault_grant.is_some() {
        details.insert("faults".to_string(), "true".to_string());
    }
    record_caller_audit(
        &state,
        auth.as_deref(),
        crate::bun::events::EventKind::Token,
        "token.created",
        details,
        format!("API token {} created with role {}", req.name, req.role),
    )
    .await;
    Json(serde_json::json!({
        "name": req.name,
        "role": req.role,
        "kind": if req.agent { "agent" } else { "human" },
        "faults": req.faults,
        "token": created.plaintext,
        "expires_at": expires_unix,
    }))
    .into_response()
}

/// How long a follower waits for the leader to answer a forwarded token or
/// join-token write. Longer than everything the leader may spend on it: 3 s
/// proving it leads, up to 10 s for the council write
/// ([`crate::council::node::WRITE_TIMEOUT`]) and 2 s waiting for its own
/// replica ([`TOKEN_REPLICATION_WAIT`]), so a slow but healthy leader's
/// answer, and the secret in it, gets through.
///
/// It's only a backstop, because the write may have committed anyway and
/// what that costs depends on the route, which is why each caller of
/// [`forward_token_write`] says so in its own error:
///
/// - a create or a rotation loses the only copy of the new secret;
/// - a revoke loses nothing: it's safe to repeat;
/// - a join token leaves a hash nobody has the plaintext for, which expires.
pub(super) const LEADER_FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long the answering node waits for its own replica to apply a write the
/// leader committed. Replication takes a few heartbeats. The write has
/// committed either way, so a node lagging further than this still answers,
/// and until its replica catches up and the next periodic refresh runs:
///
/// - a created or rotated secret gets a `401` here, and the caller still has it;
/// - the old secret of a rotation without grace keeps working here;
/// - a revoked token is out of the store, but a refresh from the lagging
///   replica can bring it back, so the answer says the node is behind.
pub(super) const TOKEN_REPLICATION_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Forward a token or join-token write to the leader with the caller's own
/// credential, so the leader repeats every check and forwarding grants
/// nothing. `timed_out` is the error for a leader that doesn't answer within
/// [`LEADER_FORWARD_TIMEOUT`]: it has to say what the caller may have lost.
async fn forward_token_write(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    path: &str,
    body: String,
    headers: &HeaderMap,
    timed_out: &str,
) -> Response {
    let forward = crate::bun::batch::forward_to_leader(state, council, path, body, headers);
    match tokio::time::timeout(LEADER_FORWARD_TIMEOUT, forward).await {
        Ok(answer) => answer,
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({ "error": timed_out })),
        )
            .into_response(),
    }
}

/// Label a successful answer the leader gave to a forwarded join-token
/// request as JSON. The proxy passes the leader's body through but not its
/// headers, and a client reading the answer expects JSON.
fn with_json_content_type(mut answer: Response) -> Response {
    if answer.status() == StatusCode::OK {
        answer.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
    }
    answer
}

/// Take a committed revoke's token out of this node's auth store now, instead
/// of leaving it working until the next periodic refresh from Raft (every 5
/// seconds), and return the message for the caller. Other nodes drop it on
/// their refresh.
///
/// The order matters. A refresh copies the replica over the store, so taking
/// the token out while the replica still holds it could be undone a moment
/// later. Waiting for the replica first means a refresh that starts after
/// this finds the token gone, and the refresh leaves the store alone when
/// this runs in the middle of one. Like the state machine, this goes by name.
async fn drop_revoked_token(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    name: &str,
) -> String {
    let applied = council
        .api_token_removal_applied(name, TOKEN_REPLICATION_WAIT)
        .await;
    if let Some(store) = &state.token_store {
        // The write lock covers one in-memory update; it's never held across I/O.
        store.write().await.retain(|token| token.name != name);
    }
    if applied {
        format!("token {name} revoked")
    } else {
        format!(
            "token {name} revoked, but this node's replica is behind: it may accept the \
             token again until it catches up"
        )
    }
}

/// Install a committed token, new or rotated, in this node's auth store now,
/// so its secret works on the next request here instead of after the next
/// periodic refresh from Raft (every 5 seconds). Other nodes pick it up on
/// theirs.
///
/// The record comes from this node's own replica, not from the request, so
/// a refresh that reads the replica after this finds the same token. For a
/// rotation that record also says what became of the old secret: it keeps
/// its grace period, or stops here at once when there is none.
async fn install_committed_token(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    token_hash: &[u8],
) {
    let Some(store) = &state.token_store else {
        return;
    };
    let Some(token) = council
        .applied_api_token(token_hash, TOKEN_REPLICATION_WAIT)
        .await
    else {
        return;
    };
    // The write lock covers one in-memory update; it's never held across I/O.
    let mut tokens = store.write().await;
    // A name can already be here: a token revoked since the last refresh, the
    // one a rotation replaces, or this one if the refresh got there first.
    match tokens.iter_mut().find(|known| known.name == token.name) {
        Some(known) => *known = token,
        None => tokens.push(token),
    }
}

/// Hand the leader's answer to a forwarded create or rotation back to the
/// caller, first installing the token here, on the node the caller will talk
/// to next.
///
/// The leader's answer holds the plaintext and no stored record, so the
/// secret's hash is what finds the record in this node's replica. A refusal
/// passes through as the leader gave it.
async fn install_forwarded_token(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    answer: Response,
) -> Response {
    #[derive(serde::Deserialize)]
    struct IssuedSecret {
        token: String,
    }

    if answer.status() != StatusCode::OK {
        return answer;
    }
    let (mut parts, body) = answer.into_parts();
    let limit = super::test_leases::MAX_LEASE_FORWARD_RESPONSE_BYTES;
    let bytes = match axum::body::to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": format!("failed to read the leader's answer: {error}")
                })),
            )
                .into_response();
        }
    };
    let token_hash = serde_json::from_slice::<IssuedSecret>(&bytes)
        .ok()
        .and_then(|issued| crate::sesame::token::hash_secret(&issued.token).ok());
    if let Some(token_hash) = token_hash {
        install_committed_token(state, council, &token_hash).await;
    }
    parts.headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, axum::body::Body::from(bytes))
}

/// Seconds since the Unix epoch; zero for a time before it.
fn unix_seconds(at: std::time::SystemTime) -> u64 {
    at.duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Give an API token a new secret under the same name (F05 I3).
///
/// The new secret works at once. The old one keeps working for the grace
/// period (24 hours unless `grace_hours` says otherwise; 0 ends it now, for
/// a leaked secret), so clients can move over without an outage. The old
/// secret is its own principal, so browser sessions opened with it end with
/// it. The token's role, scope and `[permission]` spec stay with the name.
/// Rotating the last Admin is fine: the store keeps the same Admin.
///
/// Only the leader mints, so a follower forwards the request with the
/// caller's own credential before it reads its replica, and installs the
/// result from that replica once the leader answers.
pub(super) async fn token_rotate_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RotateRequest {
        name: String,
        #[serde(default)]
        grace_hours: Option<u64>,
    }

    let req: RotateRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };
    let grace = match req.grace_hours {
        None => crate::sesame::token::DEFAULT_ROTATION_GRACE,
        Some(hours) => match hours.checked_mul(3_600) {
            Some(seconds) => std::time::Duration::from_secs(seconds),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "grace_hours is too large" })),
                )
                    .into_response();
            }
        },
    };

    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };
    if let Some(council) = crate::bun::leadership::council_to_forward_to(&state).await {
        // Rotating again after a lost answer isn't a clean retry: the first
        // rotation made its secret the previous one, so the second ends the
        // secret clients still hold at once, grace or no grace.
        let answer = forward_token_write(
            &state,
            council,
            "/v1/token/rotate",
            body,
            &headers,
            "the leader didn't answer in time; the rotation may have committed with its \
             new secret lost, so check the token's created time in `relish token list` \
             first: rotating it again would end the old secret at once",
        )
        .await;
        return install_forwarded_token(&state, council, answer).await;
    }
    let Some(stored) = council
        .security_state()
        .await
        .api_tokens
        .iter()
        .find(|token| token.name == req.name)
        .cloned()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("no API token named {:?}", req.name) })),
        )
            .into_response();
    };

    // Hashing the new secret is one SHA-256 (#912), so it runs inline.
    let rotated =
        match crate::sesame::token::rotate_token(&stored, std::time::SystemTime::now(), grace) {
            Ok(rotated) => rotated,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        };
    let expires_at = rotated.rotation.expires_at.map(unix_seconds);
    let previous_valid_until = rotated.rotation.previous_valid_until.map(unix_seconds);

    match council
        .write(crate::council::RaftRequest::RotateApiToken(
            rotated.rotation.clone(),
        ))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": reason })),
            )
                .into_response();
        }
        Ok(_) => {}
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    install_committed_token(&state, council, &rotated.rotation.token_hash).await;

    let mut details = std::collections::BTreeMap::from([("token".to_string(), req.name.clone())]);
    let summary = match previous_valid_until {
        Some(until) => {
            details.insert("previous_valid_until".to_string(), until.to_string());
            format!(
                "API token {} rotated; the old secret works until {until}",
                req.name
            )
        }
        None => {
            details.insert("previous_valid_until".to_string(), "now".to_string());
            format!(
                "API token {} rotated; the old secret stopped working at once",
                req.name
            )
        }
    };
    record_caller_audit(
        &state,
        auth.as_deref(),
        crate::bun::events::EventKind::Token,
        "token.rotated",
        details,
        summary,
    )
    .await;
    Json(serde_json::json!({
        "name": req.name,
        "token": rotated.plaintext,
        "expires_at": expires_at,
        "previous_valid_until": previous_valid_until,
    }))
    .into_response()
}

/// List the join tokens the council holds: their node id, expiry and
/// whether they've been used, never the token.
///
/// The leader answers. A follower forwards the request with the caller's
/// own credential, because its replica can lag and miss a token the leader
/// just committed.
pub(super) async fn join_token_list_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };
    if let Some(council) = crate::bun::leadership::council_to_forward_to(&state).await {
        let forward = crate::bun::batch::forward_get_to_leader(
            &state,
            council,
            "/v1/join-token/list",
            &headers,
        );
        return match tokio::time::timeout(LEADER_FORWARD_TIMEOUT, forward).await {
            Ok(answer) => with_json_content_type(answer),
            Err(_) => (
                StatusCode::GATEWAY_TIMEOUT,
                Json(serde_json::json!({
                    "error": "the leader didn't answer in time; listing again is safe"
                })),
            )
                .into_response(),
        };
    }
    let security = council.security_state().await;
    Json(serde_json::json!({
        "join_tokens": crate::sesame::join::summarise_join_tokens(&security),
    }))
    .into_response()
}

/// Revoke every unused join token for a node id: each is marked consumed
/// through Raft, so none of them can enrol that node any more.
///
/// Only the leader writes, and only its state machine is sure to hold every
/// token, so a follower forwards the request with the caller's own
/// credential and the leader repeats every check, as for a create.
pub(super) async fn join_token_revoke_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RevokeRequest {
        node_id: String,
    }
    let req: RevokeRequest = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };
    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };
    if let Some(council) = crate::bun::leadership::council_to_forward_to(&state).await {
        let answer = forward_token_write(
            &state,
            council,
            "/v1/join-token/revoke",
            body,
            &headers,
            "the leader didn't answer in time, so the revoke may or may not have committed; \
             revoking again is safe",
        )
        .await;
        return with_json_content_type(answer);
    }
    let security = council.security_state().await;
    let hashes = crate::sesame::join::join_tokens_to_revoke(&security, &req.node_id);
    for token_hash in &hashes {
        if let Err(e) = council
            .write(crate::council::RaftRequest::ConsumeJoinToken {
                token_hash: *token_hash,
            })
            .await
        {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": format!("failed to revoke join tokens (try the cluster leader): {e}")
                })),
            )
                .into_response();
        }
    }
    record_caller_audit(
        &state,
        auth.as_deref(),
        crate::bun::events::EventKind::Token,
        "join_token.revoked",
        std::collections::BTreeMap::from([
            ("node_id".to_string(), req.node_id.clone()),
            ("revoked".to_string(), hashes.len().to_string()),
        ]),
        format!(
            "{} join token(s) revoked for node {}",
            hashes.len(),
            req.node_id
        ),
    )
    .await;
    Json(serde_json::json!({ "node_id": req.node_id, "revoked": hashes.len() })).into_response()
}

/// Create a short-lived, single-use node join token and persist its hash.
///
/// This is deliberately separate from API bearer-token management. The
/// plaintext exists only in this request and response; Raft receives the
/// SHA-256 hash, expiry and attestation policy.
///
/// Only the leader mints. A follower forwards the request with the caller's
/// own credential and generates nothing itself. Join tokens live in Raft
/// alone, not in the auth store, so there's nothing to install afterwards.
pub(super) async fn join_token_create_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }

    fn default_ttl_seconds() -> u64 {
        crate::sesame::join::DEFAULT_JOIN_TOKEN_TTL.as_secs()
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CreateRequest {
        #[serde(default = "default_ttl_seconds")]
        ttl_seconds: u64,
        /// The node id this token may enrol (M4). Required: a token is bound to
        /// exactly one node id so it cannot be replayed to impersonate another.
        #[serde(default)]
        node_id: String,
        /// A token for a seed (`relish image seed`): it may wait on a USB
        /// stick for days, so it may last up to a week (G6).
        #[serde(default)]
        seed: bool,
    }

    let req: CreateRequest = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };

    let Some(ref council) = state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council available" })),
        )
            .into_response();
    };

    if let Some(council) = crate::bun::leadership::council_to_forward_to(&state).await {
        let answer = forward_token_write(
            &state,
            council,
            "/v1/join-token/create",
            body,
            &headers,
            "the leader didn't answer in time; a join token may have committed, but its \
             secret is lost, so nobody can use it and it expires by itself: create another",
        )
        .await;
        return with_json_content_type(answer);
    }

    let ttl = std::time::Duration::from_secs(req.ttl_seconds);
    let created = if req.seed {
        crate::sesame::join::create_seed_join_token(ttl, &req.node_id)
    } else {
        crate::sesame::join::create_join_token(ttl, &req.node_id)
    };
    let (plaintext, join_token) = match created {
        Ok(created) => created,
        Err(error @ crate::sesame::join::JoinError::InvalidNodeId(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response();
        }
        Err(crate::sesame::join::JoinError::InvalidTtl { .. }) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!(
                        "ttl_seconds must be between {} and {}",
                        crate::sesame::join::MIN_JOIN_TOKEN_TTL.as_secs(),
                        if req.seed {
                            crate::sesame::join::MAX_SEED_JOIN_TOKEN_TTL
                        } else {
                            crate::sesame::join::MAX_JOIN_TOKEN_TTL
                        }
                        .as_secs(),
                    )
                })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let expires_at = join_token
        .expires_at
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    match council
        .write(crate::council::RaftRequest::CreateJoinToken(join_token))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": reason })),
        )
            .into_response(),
        Ok(_) => {
            record_caller_audit(
                &state,
                auth.as_deref(),
                crate::bun::events::EventKind::Token,
                "join_token.created",
                std::collections::BTreeMap::from([
                    ("node_id".to_string(), req.node_id.clone()),
                    ("ttl_seconds".to_string(), req.ttl_seconds.to_string()),
                ]),
                format!("join token created for node {}", req.node_id),
            )
            .await;
            Json(serde_json::json!({
                "token": plaintext,
                "ttl_seconds": req.ttl_seconds,
                "expires_at": expires_at,
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": format!("failed to commit join token: {e}")
            })),
        )
            .into_response(),
    }
}

/// `POST /v1/perimeter/admit {"address", "minutes"}`: open a join window
/// (G2), letting one address through this node's perimeter firewall for up
/// to an hour so a machine being claimed can enrol. Enrolment still needs
/// its join token; this only lets the packets in.
pub(super) async fn perimeter_admit_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    body: String,
) -> Response {
    if let Err(resp) =
        crate::sesame::auth::authorize_user(auth.as_deref(), crate::sesame::types::ApiRole::Admin)
    {
        return resp;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    if let Err(response) = enforce_cluster_permission(
        &state,
        auth.as_deref(),
        crate::config::PermissionAction::Admin,
    )
    .await
    {
        return response;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct AdmitRequest {
        address: std::net::IpAddr,
        minutes: u64,
    }
    let request: AdmitRequest = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid JSON: {e}") })),
            )
                .into_response();
        }
    };
    let duration = std::time::Duration::from_secs(request.minutes.saturating_mul(60));
    if duration.is_zero() || duration > crate::firewall::rules::JoinWindows::MAX {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "minutes must be between 1 and 60" })),
        )
            .into_response();
    }
    match ask_agent(&state.cmd_tx, |response| AgentCommand::OpenJoinWindow {
        address: request.address,
        duration,
        response,
    })
    .await
    {
        Ok(()) => Json(serde_json::json!({
            "address": request.address,
            "minutes": request.minutes,
        }))
        .into_response(),
        Err(response) => response,
    }
}

/// An agent token's lifetime when none is asked for: 8 hours (#1682).
pub(crate) const DEFAULT_AGENT_TOKEN_TTL_SECONDS: u64 = 8 * 60 * 60;

/// The longest agent token: 7 days.
pub(crate) const MAX_AGENT_TOKEN_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Why a request for a fault grant (#2845) can't have one, if it can't: the
/// grant is for an agent token, with the `deployer` role it's judged with
/// on the fault routes, confined to namespaces it names.
fn fault_grant_refusal(
    role: &str,
    agent: bool,
    faults: bool,
    scope: &crate::sesame::types::TokenScope,
) -> Option<String> {
    if !faults {
        return None;
    }
    if !agent {
        return Some(
            "faults is a grant for an agent token (--agent); a person's deployer token \
             already injects faults"
                .to_string(),
        );
    }
    if role != "deployer" {
        return Some("an agent token with the fault grant needs --role deployer".to_string());
    }
    if scope
        .namespaces
        .as_ref()
        .is_none_or(|namespaces| namespaces.is_empty())
    {
        return Some(
            "an agent token with the fault grant needs --namespaces: it injects faults only \
             in the namespaces it names"
                .to_string(),
        );
    }
    None
}

/// Why a token request breaks the agent token rules, or the lifetime
/// rules every token shares, if it does.
fn agent_token_refusal(
    role: &str,
    agent: bool,
    ttl_days: Option<u64>,
    ttl_seconds: Option<u64>,
    no_expiry: bool,
) -> Option<String> {
    if ttl_seconds.is_some() && (ttl_days.is_some() || no_expiry) {
        return Some("ttl_seconds can't be given with ttl_days or no_expiry".to_string());
    }
    if ttl_seconds == Some(0) {
        return Some("ttl_seconds must be positive".to_string());
    }
    if !agent {
        return None;
    }
    if role == "admin" {
        return Some(
            "an agent token is read-only or deployer, never admin: the boundary is the token"
                .to_string(),
        );
    }
    if no_expiry || ttl_days.is_some() {
        return Some(
            "an agent token's lifetime is set with ttl_seconds (--ttl), at most 7 days".to_string(),
        );
    }
    if ttl_seconds.is_some_and(|seconds| seconds > MAX_AGENT_TOKEN_TTL_SECONDS) {
        return Some("an agent token lives at most 7 days".to_string());
    }
    None
}
