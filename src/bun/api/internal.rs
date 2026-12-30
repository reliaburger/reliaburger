//! Node-to-node routes: decommission, endpoint withdrawal receipts,
//! workload CSRs, producer retirement and placements.

use super::*;

/// Retire an identity only on an explicit, authenticated operator attestation.
pub(super) async fn node_decommission_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(request): Json<crate::cluster::retirement::DecommissionRequest>,
) -> Response {
    use crate::council::{CouncilResponse, RaftRequest};
    let Some(auth) = auth.as_deref() else {
        return (
            StatusCode::UNAUTHORIZED,
            "an authenticated operator is required",
        )
            .into_response();
    };
    if let Err(response) =
        crate::sesame::auth::authorize_user(Some(auth), crate::sesame::types::ApiRole::Admin)
    {
        return response;
    }
    if let Err(response) = crate::sesame::auth::require_unscoped(Some(auth)) {
        return response;
    }
    if let Err(response) =
        enforce_cluster_permission(&state, Some(auth), crate::config::PermissionAction::Admin).await
    {
        return response;
    }
    if let Err(error) = request.validate() {
        return (StatusCode::BAD_REQUEST, error).into_response();
    }
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        details: std::collections::BTreeMap::from([
            ("target_node".to_string(), request.node_id.clone()),
            ("reason".to_string(), request.reason.clone()),
        ]),
        ..crate::bun::audit::AuditNote::default()
    });
    let Some(council) = &state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "decommissioning requires a cluster council",
        )
            .into_response();
    };
    if !confirmed_lease_leader(council).await {
        return forward_test_lease_request(
            &state,
            council,
            reqwest::Method::POST,
            "/v1/nodes/decommission",
            &headers,
            Some(&request),
        )
        .await;
    }
    let (is_self, membership_log_id) = {
        let metrics = council.metrics();
        let metrics = metrics.borrow();
        (
            metrics
                .membership_config
                .membership()
                .get_node(&metrics.id)
                .is_some_and(|node| node.name == request.node_id),
            *metrics.membership_config.log_id(),
        )
    };
    if is_self {
        return (
            StatusCode::CONFLICT,
            "stop or fence the target and retry through a surviving leader",
        )
            .into_response();
    }
    let write = council.write(RaftRequest::DecommissionNode {
        node_id: request.node_id,
        retired_by: auth.principal_id.clone(),
        reason: request.reason,
        retired_at_unix_ms: crate::testkit::lease::now_unix_millis(),
        membership_log_id,
    });
    match tokio::time::timeout(std::time::Duration::from_secs(10), write).await {
        Ok(Ok(CouncilResponse::NodeDecommissioned { retirement })) => {
            Json(retirement).into_response()
        }
        Ok(Ok(CouncilResponse::Refused { reason })) => {
            (StatusCode::CONFLICT, reason).into_response()
        }
        Ok(Ok(_)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected decommission response",
        )
            .into_response(),
        Ok(Err(error)) => (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "decommission outcome unknown; repeat the same request",
        )
            .into_response(),
    }
}

/// Existing TLS connections must observe an identity retirement, and a
/// Node CA retirement, too.
///
/// A connection's client leaf is checked once, at the handshake. A node
/// that renews keeps the connections its client pooled before, and they go
/// on carrying the leaf it renewed away from. Once a finalised Node CA
/// rotation retires that leaf's CA, every handler that checks the peer
/// would refuse every request on such a connection, and nothing makes the
/// client open a new one: its placement polls failed until the connection
/// happened to close, its view lease lapsed, and cross-node routing stopped
/// (#2713). So a leaf no trusted Node CA vouches for any more is refused
/// here, and the connection closed with it, so the client's next request
/// handshakes again with the leaf it holds now.
pub(super) async fn refuse_stale_tls_peer(
    State(state): State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if let (Some(council), Some(peer)) = (
        &state.council,
        request
            .extensions()
            .get::<crate::sesame::renewal::TlsPeerCertificate>(),
    ) {
        // An identity we can't read might belong to a retired node, so refuse it.
        let Ok(uris) = crate::sesame::cert::subject_uri_sans(&peer.0) else {
            return (
                StatusCode::FORBIDDEN,
                "peer certificate identity is unreadable",
            )
                .into_response();
        };
        let nodes: Vec<&str> = uris
            .iter()
            .filter_map(|uri| crate::sesame::ca::node_id_from_spiffe_uri(uri))
            .collect();
        // Copy both out of one read; the signature checks run after it.
        let (retired, trust) = council
            .read_desired(|desired| {
                let security = &desired.security_state;
                (
                    nodes
                        .iter()
                        .any(|node| security.crl.retired_nodes.contains_key(*node)),
                    crate::sesame::trust::TrustSet::from_state(security),
                )
            })
            .await;
        if retired {
            return (
                StatusCode::FORBIDDEN,
                "node identity is retired; fresh enrolment is required",
            )
                .into_response();
        }
        // A council not yet seeded has no trust set to judge by; the
        // handshake's own check stands.
        if let Some(trust) = trust
            && trust.validate_node_leaf(&peer.0).is_err()
        {
            return reconnect_with_a_current_leaf();
        }
    }
    next.run(request).await
}

/// The refusal the handlers would give, plus `Connection: close`: the server
/// closes the connection after this answer, and the client doesn't pool it.
fn reconnect_with_a_current_leaf() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(axum::http::header::CONNECTION, "close")],
        "this connection's client certificate is no longer trusted; reconnect with the current one",
    )
        .into_response()
}

/// Receipts must reach the leader directly, preserving the consumer's TLS identity.
pub(super) async fn endpoint_withdrawal_receipt_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(receipt): Json<crate::onion::withdrawal::EndpointWithdrawalReceipt>,
) -> Response {
    if let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    if let Err(error) = receipt.compatibility.require_current() {
        return (StatusCode::CONFLICT, error.to_string()).into_response();
    }
    let Some(peer) = peer else {
        return (
            StatusCode::FORBIDDEN,
            "endpoint receipts require a TLS node certificate",
        )
            .into_response();
    };
    let Some(council) = &state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no endpoint council available",
        )
            .into_response();
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let security = council
            .security_state_confirmed(crate::council::LEADER_CONFIRMATION)
            .await
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?;
        let node_id = crate::sesame::renewal::validate_peer(&peer, &security)
            .map_err(|error| (StatusCode::FORBIDDEN, error.to_string()))?;
        council
            .write(crate::council::RaftRequest::AcknowledgeEndpointWithdrawal {
                node_id,
                generation: receipt.generation,
            })
            .await
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))
    })
    .await;
    match result {
        Ok(Ok(crate::council::CouncilResponse::Applied { .. })) => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Ok(crate::council::CouncilResponse::Refused { reason })) => {
            (StatusCode::CONFLICT, reason).into_response()
        }
        Ok(Ok(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "endpoint receipt is unconfirmed",
        )
            .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "endpoint receipt outcome unknown; repeat the same receipt",
        )
            .into_response(),
    }
}

/// Producers contact the leader directly so forwarding cannot replace their TLS identity.
/// `POST /v1/cluster/workload-csr` — sign a workload CSR for a follower.
///
/// Only the leader can sign (the CA read is linearised and the serial comes
/// from Raft). The caller is identified by its node certificate, and the
/// SPIFFE identity is derived from the instance id, which must belong to an
/// app scheduled on that node.
pub(super) async fn workload_csr_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(request): Json<crate::cluster::workload_identity::WorkloadCsrRequest>,
) -> Response {
    use crate::cluster::workload_identity::{SignedWorkload, WorkloadCsrResponse, authorise};
    use base64::Engine as _;
    if let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    if let Err(error) = request.compatibility.require_current() {
        return (StatusCode::CONFLICT, error.to_string()).into_response();
    }
    let Some(peer) = peer else {
        return (
            StatusCode::FORBIDDEN,
            "workload signing requires a TLS node certificate",
        )
            .into_response();
    };
    let Some(council) = &state.council else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no council available").into_response();
    };
    let Ok(csr_der) = base64::engine::general_purpose::STANDARD.decode(&request.csr_der) else {
        return (StatusCode::BAD_REQUEST, "workload CSR is not base64").into_response();
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let security = council
            .security_state_confirmed(crate::council::LEADER_CONFIRMATION)
            .await
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?;
        let node_id = crate::sesame::renewal::validate_peer(&peer, &security)
            .map_err(|error| (StatusCode::FORBIDDEN, error.to_string()))?;
        let desired = council.desired_state().await;
        let (namespace, name) = authorise(
            &desired,
            &node_id,
            &request.instance_id,
            request.workload_type,
        )
        .map_err(|reason| (StatusCode::FORBIDDEN, reason))?;
        let spiffe_uri = crate::bun::agent::workload_spiffe_uri(
            &state.trust_domain,
            &namespace,
            &name,
            request.workload_type,
        );
        council
            .sign_workload_csr(
                &csr_der,
                &spiffe_uri,
                crate::sesame::identity::CertUsage::Mtls,
                &state.trust_domain,
                &node_id,
                &request.instance_id,
            )
            .await
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))
    })
    .await;
    match result {
        Ok(Ok(signed)) => Json(WorkloadCsrResponse::encode(&SignedWorkload {
            cert_der: signed.cert_der,
            workload_ca_cert_der: signed.workload_ca_cert_der,
            root_ca_cert_der: signed.root_ca_cert_der,
            ca_bundle_der: signed.ca_bundle_der,
            jwt_token: signed.jwt_token,
            api_jwt_token: signed.api_jwt_token,
        }))
        .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => (StatusCode::GATEWAY_TIMEOUT, "workload signing timed out").into_response(),
    }
}

pub(super) async fn producer_retirement_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(receipt): Json<crate::onion::producer::ProducerRetirementRequest>,
) -> Response {
    if let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    if let Err(error) = receipt.compatibility.require_current() {
        return (StatusCode::CONFLICT, error.to_string()).into_response();
    }
    let Some(peer) = peer else {
        return (
            StatusCode::FORBIDDEN,
            "producer retirement requires a TLS node certificate",
        )
            .into_response();
    };
    let Some(council) = &state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no endpoint council available",
        )
            .into_response();
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let security = council
            .security_state_confirmed(crate::council::LEADER_CONFIRMATION)
            .await
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?;
        let node_id = crate::sesame::renewal::validate_peer(&peer, &security)
            .map_err(|error| (StatusCode::FORBIDDEN, error.to_string()))?;
        // A producer asks again every 500 ms while it waits for the other
        // nodes (#1355). Once the fence has committed, the read above has
        // proved this state current, and a repeat write would change
        // nothing, so answer from it rather than commit a no-op (#1440).
        if let Some(released) = council
            .committed_producer_release(&node_id, &receipt.execution)
            .await
        {
            return Ok((
                node_id,
                crate::council::CouncilResponse::EndpointExecutionRetired { released },
            ));
        }
        council
            .write(crate::council::RaftRequest::RetireEndpointExecution {
                node_id: node_id.clone(),
                execution: receipt.execution.clone(),
            })
            .await
            .map(|response| (node_id, response))
            .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error.to_string()))
    })
    .await;
    match result {
        Ok(Ok((
            node_id,
            crate::council::CouncilResponse::EndpointExecutionRetired { released: true },
        ))) => Json(crate::onion::producer::ProducerReleaseConfirmation {
            node_id,
            execution: receipt.execution,
        })
        .into_response(),
        Ok(Ok((
            _,
            crate::council::CouncilResponse::EndpointExecutionRetired { released: false },
        ))) => StatusCode::ACCEPTED.into_response(),
        Ok(Ok((_, crate::council::CouncilResponse::Refused { reason }))) => {
            (StatusCode::CONFLICT, reason).into_response()
        }
        Ok(Ok(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "producer retirement is unconfirmed",
        )
            .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "producer retirement outcome unknown; repeat the same retirement",
        )
            .into_response(),
    }
}

/// Whether this request reaches a plaintext cluster that has no credential
/// anywhere: no authenticated caller, no service token (so no master key),
/// plain HTTP and no API token yet. That's the bootstrap window, where the
/// API already admits anonymous callers, and a node has nothing to present.
pub(super) async fn credential_free_development_cluster(
    auth: Option<&crate::sesame::auth::AuthContext>,
    state: &ApiState,
) -> bool {
    auth.is_none()
        && state.service_token.is_none()
        && state.cluster_http.scheme() == "http"
        && match &state.token_store {
            Some(tokens) => tokens.read().await.is_empty(),
            None => true,
        }
}

/// `POST /v1/rollouts/failed` — a node's placement reconciler reports that
/// its rollout of an app failed (#692, D11-B). The leader commits
/// `RolloutFailed`, and stops handing that spec to nodes until a different
/// one is applied. Only the leader can answer: the report goes to it.
///
/// A credential-free development cluster has no service token for the node
/// to present, so there the report is taken without one, but only for a
/// node the app is placed on (#1067).
pub(super) async fn rollout_failed_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(report): Json<crate::cluster::rollout::RolloutFailureReport>,
) -> Response {
    let credential_free = credential_free_development_cluster(auth.as_deref(), &state).await;
    if !credential_free && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    let Some(council) = &state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "not running in cluster mode",
        )
            .into_response();
    };
    if !confirmed_lease_leader(council).await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "rollout failures go to the current leader",
        )
            .into_response();
    }
    // A node speaks only for itself: over mTLS the report must name the
    // node the certificate belongs to, as placements and CSRs do.
    if let Some(peer) = peer {
        let security = council.desired_state().await.security_state;
        match crate::sesame::renewal::validate_peer(&peer, &security) {
            Ok(identity) if identity == report.node => {}
            _ => {
                return (
                    StatusCode::FORBIDDEN,
                    "a rollout failure must name the node that reports it",
                )
                    .into_response();
            }
        }
    }
    let app_id = crate::meat::AppId::new(&report.app_name, &report.namespace);
    // Nobody vouches for an unauthenticated report, so it can speak only for
    // a node that has the app to fail.
    if credential_free {
        let node = crate::meat::NodeId::new(&report.node);
        let placed = council
            .desired_state()
            .await
            .scheduling
            .get(&app_id)
            .is_some_and(|placements| placements.iter().any(|p| p.node_id == node));
        if !placed {
            return (
                StatusCode::FORBIDDEN,
                "an unauthenticated rollout failure must name a node the app is placed on",
            )
                .into_response();
        }
    }
    let request = crate::council::RaftRequest::RolloutFailed {
        app_id,
        failure: crate::meat::deploy_types::RolloutFailure {
            fingerprint: report.fingerprint,
            node: report.node,
            reason: report.reason,
            at_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as u64)
                .unwrap_or_default(),
        },
    };
    match tokio::time::timeout(std::time::Duration::from_secs(10), council.write(request)).await {
        Ok(Ok(crate::council::CouncilResponse::Refused { reason })) => {
            (StatusCode::CONFLICT, reason).into_response()
        }
        Ok(Ok(_)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "rollout failure outcome unknown; the node reports it again",
        )
            .into_response(),
    }
}

/// `GET /v1/placements/{node_id}` — the apps (and per-node replica
/// counts) the leader has assigned to a node. Served from the Raft
/// state machine; reconcilers poll this every couple of seconds.
pub(super) async fn placements_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Path(node_id): Path<String>,
) -> Response {
    // Credential-free development clusters already expose placements. Adding
    // a retained consumer cannot authorise cleanup; receipt endpoints must
    // separately authenticate permission to discharge that obligation.
    let development_without_credentials =
        credential_free_development_cluster(auth.as_deref(), &state).await;
    if !development_without_credentials
        && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    if let Err(reason) = crate::cluster::retirement::validate_node_id(&node_id) {
        return (StatusCode::BAD_REQUEST, reason).into_response();
    }
    let Some(council) = &state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "not running in cluster mode" })),
        )
            .into_response();
    };

    if !confirmed_lease_leader(council).await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "placements require a current leader",
        )
            .into_response();
    }
    // Each read below copies only what it needs out of the state machine:
    // the whole desired state names every node, so cloning it on every poll
    // made each poll cost the size of the fleet (#1412).
    let security = council
        .read_desired(|desired| desired.security_state.clone())
        .await;
    // Receipts must come from this same TLS identity. A plaintext consumer
    // could never send one, so registering it would only freeze discovery.
    let authenticated_consumer = peer.is_some();
    if let Some(peer) = peer {
        match crate::sesame::renewal::validate_peer(&peer, &security) {
            Ok(identity) if identity == node_id => {}
            _ => {
                return (
                    StatusCode::FORBIDDEN,
                    "placement consumer does not match TLS identity",
                )
                    .into_response();
            }
        }
    } else if state.cluster_http.scheme() == "https" {
        return (
            StatusCode::FORBIDDEN,
            "placement consumers require a TLS node certificate",
        )
            .into_response();
    }
    if security.crl.retired_nodes.contains_key(&node_id) {
        return (
            StatusCode::GONE,
            "node identity is retired; fresh enrolment is required",
        )
            .into_response();
    }
    // Record the contact before reading which consumers are registered. A
    // discharge takes the same lock, so either it sees this contact and
    // leaves the node alone, or it finishes first and the read below finds
    // the node unregistered.
    if authenticated_consumer {
        let recorded = {
            let mut contacts = council.consumer_contacts().lock().await;
            let now = std::time::Instant::now();
            contacts.observe_term(council.current_term(), now);
            contacts.record(&node_id, now)
        };
        if !recorded {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "endpoint consumer discharge in progress; poll again",
            )
                .into_response();
        }
    }
    // Registration precedes every first exposure. Once committed, a consumer
    // stays accountable until its view lease lapses and the leader discharges
    // it, or the operator permanently fences it.
    if authenticated_consumer
        && !council
            .read_desired(|desired| desired.endpoint_consumers.contains(&node_id))
            .await
    {
        let registration = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            council.write(crate::council::RaftRequest::RegisterEndpointConsumer {
                node_id: node_id.clone(),
            }),
        )
        .await;
        match registration {
            Ok(Ok(crate::council::CouncilResponse::Applied { .. })) => {}
            Ok(Ok(crate::council::CouncilResponse::Refused { reason })) => {
                return (StatusCode::CONFLICT, reason).into_response();
            }
            _ => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "endpoint consumer registration is unconfirmed",
                )
                    .into_response();
            }
        }
    }
    let node = crate::meat::NodeId::new(&node_id);

    // One snapshot answers the poll: the registration it checks and every
    // field it serves come from the same committed state.
    let snapshot = council
        .read_desired(|desired| {
            if authenticated_consumer && !desired.endpoint_consumers.contains(&node_id) {
                return None;
            }
            Some(PlacementSnapshot {
                inputs: crate::cluster::placement_index::PlacementInputs::of(desired),
                retirements: lease_retirements(desired, &node),
                endpoint_generation: desired.endpoint_withdrawals.generation,
                endpoint_catalog: desired.endpoint_catalog.clone(),
                endpoint_withdrawals: desired
                    .endpoint_withdrawals
                    .pending
                    .iter()
                    .filter(|(_, withdrawal)| withdrawal.consumers.contains(&node_id))
                    .map(|(generation, withdrawal)| {
                        crate::onion::withdrawal::EndpointWithdrawalInstruction {
                            generation: *generation,
                            services: withdrawal.services.clone(),
                        }
                    })
                    .collect(),
                ingress: crate::cluster::orchestrate::cluster_ingress(desired),
                moves: crate::moves::node_view(desired, &node),
                move_generation: crate::moves::council_generation(desired),
                standbys: crate::standby::node::node_view(desired, &node),
                standby_standing: crate::standby::node::standing(desired, &node),
            })
        })
        .await;
    let Some(snapshot) = snapshot else {
        return (StatusCode::GONE, "endpoint consumer identity was retired").into_response();
    };
    // The index does the cluster-wide work once per change, so a poll costs
    // only this node's own apps.
    let apps = state.placement_index.lock().await.node_assignments(
        &snapshot.inputs,
        &node,
        tokio::time::Instant::now(),
    );

    Json(crate::cluster::orchestrate::NodeAssignments {
        apps,
        retirements: snapshot.retirements,
        // All discovery fields describe the same committed state; serving them
        // does not discharge any cleanup obligation.
        endpoint_generation: snapshot.endpoint_generation,
        endpoint_catalog: (*snapshot.endpoint_catalog).clone(),
        endpoint_withdrawals: snapshot.endpoint_withdrawals,
        ingress: snapshot.ingress,
        epochs: snapshot.moves.0,
        moves: snapshot.moves.1,
        move_generation: snapshot.move_generation,
        standbys: snapshot.standbys,
        standby_standing: snapshot.standby_standing,
    })
    .into_response()
}

/// What one placement poll copies out of the desired state.
struct PlacementSnapshot {
    inputs: crate::cluster::placement_index::PlacementInputs,
    retirements: Vec<crate::cluster::orchestrate::LeaseRetirement>,
    endpoint_generation: u64,
    endpoint_catalog: crate::council::types::Shared<crate::onion::catalog::EndpointCatalog>,
    endpoint_withdrawals: Vec<crate::onion::withdrawal::EndpointWithdrawalInstruction>,
    ingress: Vec<crate::cluster::orchestrate::IngressAssignment>,
    /// Each moved replica's epoch here, and the moves the node is in (#657).
    moves: (
        Vec<crate::moves::node::ReplicaGrant>,
        crate::moves::node::NodeMoves,
    ),
    /// The council the epochs belong to.
    move_generation: String,
    /// The standbys the node takes part in (#2114).
    standbys: Vec<crate::standby::node::StandbyOrder>,
    /// What the node keeps and the standbys it's the home of (#2114).
    standby_standing: crate::standby::node::StandbyStanding,
}

/// The confirmed-cleanup instructions for `node`: placements of cleaning
/// test leases whose apps have left the desired state.
fn lease_retirements(
    desired: &crate::council::types::DesiredState,
    node: &crate::meat::NodeId,
) -> Vec<crate::cluster::orchestrate::LeaseRetirement> {
    desired
        .test_leases
        .values()
        .filter(|lease| {
            matches!(
                lease.state,
                crate::testkit::lease::TestLeaseState::Cleaning { .. }
            )
        })
        .flat_map(|lease| {
            lease
                .placements
                .iter()
                .filter(|placement| {
                    &placement.node_id == node && !desired.apps.contains_key(&placement.app_id)
                })
                .map(|placement| crate::cluster::orchestrate::LeaseRetirement {
                    lease_id: lease.lease_id.clone(),
                    placement: placement.clone(),
                })
        })
        .collect()
}
