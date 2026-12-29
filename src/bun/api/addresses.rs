//! Failover addresses (#2109): the holders' renewals and releases, the
//! listing, and the commands that move and remove an address.
//!
//! A renewal is answered only by a leader that has just proved it leads:
//! the proof (one shared quorum round, [`crate::council::CouncilNode::is_leader`])
//! starts after the renewal arrived, so a leader cut off in a minority stops
//! keeping holders alive. The answer is recorded in the leader's contacts,
//! never in Raft.

use super::*;

use crate::address::status::{AddressListing, listing};
use crate::address::types::{MoveCommand, ReleaseOutcome, ReleaseRequest};
use crate::address::{AddressChange, AddressName, ReleaseReason, RenewRequest};

fn refuse(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": error.into() }))).into_response()
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Check that a node-to-leader call comes from the node it names: on a TLS
/// cluster, the node's own certificate. The caller has already required the
/// service token.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
pub(super) async fn authorise_node(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    peer: Option<&crate::sesame::renewal::TlsPeerCertificate>,
    node_id: &str,
) -> Result<(), Response> {
    if let Err(reason) = crate::cluster::retirement::validate_node_id(node_id) {
        return Err(refuse(StatusCode::BAD_REQUEST, reason));
    }
    match peer {
        Some(peer) => {
            // The node's own replica, or on a node with no Raft seat the
            // leader's view it fetched (#1477): a seatless source checks
            // the target that pulls a moved volume (#657 step 2, S2-5).
            let security = council.security_state().await;
            match crate::sesame::renewal::validate_peer(peer, &security) {
                Ok(identity) if identity == node_id => Ok(()),
                _ => Err(refuse(
                    StatusCode::FORBIDDEN,
                    "the node this request names does not match its TLS identity",
                )),
            }
        }
        None if state.cluster_http.scheme() == "https" => Err(refuse(
            StatusCode::FORBIDDEN,
            "a node-to-node request needs a TLS node certificate",
        )),
        None => Ok(()),
    }
}

/// `POST /v1/addresses/renew` — a node's renewal, once a second. Answered
/// only after a leadership proof, with the addresses the node holds in
/// committed state and every declared address.
pub(super) async fn address_renew_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(request): Json<RenewRequest>,
) -> Response {
    // A credential-free development cluster has no service token to show.
    let development =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !development && let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "not running in cluster mode",
        );
    };
    if let Err(response) = authorise_node(&state, council, peer.as_deref(), &request.node_id).await
    {
        return response;
    }
    // With nothing declared there is nothing to hold, and a proof a second
    // from every ingress node would be load for nothing.
    let named_leader = {
        let metrics = council.metrics();
        let metrics = metrics.borrow();
        metrics.current_leader == Some(metrics.id)
    };
    let nothing_declared = council
        .read_desired(|desired| desired.addresses.records.is_empty())
        .await;
    if named_leader && nothing_declared {
        // Keep where the node is, so the first `relish apply` of an
        // address can warn when no node is on its segment.
        council
            .address_contacts()
            .lock()
            .await
            .note_report(crate::meat::NodeId(request.node_id), request.report);
        return Json(crate::address::RenewAnswer::default()).into_response();
    }
    // The proof starts after this request arrived, so it says this node
    // leads now, not merely that it did a moment ago. A settled leader gets
    // a few rounds to prove it (#1009); the holder's lease runs from when
    // it sent, so a late answer only shortens it.
    if !crate::bun::leadership::leads(council).await {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "address renewals go to a leader that can prove it leads",
        );
    }
    let node = crate::meat::NodeId(request.node_id.clone());
    {
        let mut contacts = council.address_contacts().lock().await;
        let now = std::time::Instant::now();
        contacts.observe_term(council.current_term(), now);
        contacts.record(node.clone(), request.report, now);
    }
    let answer = council
        .read_desired(|desired| desired.addresses.answer_for(&node))
        .await;
    Json(answer).into_response()
}

/// `POST /v1/addresses/release` — a holder gave an address up. Only the
/// leader writes it; a follower answers 503 and the holder tries again.
pub(super) async fn address_release_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(request): Json<ReleaseRequest>,
) -> Response {
    // A credential-free development cluster has no service token to show.
    let development =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !development && let Err(response) = crate::sesame::auth::require_system(auth.as_deref()) {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "not running in cluster mode",
        );
    };
    if let Err(response) = authorise_node(&state, council, peer.as_deref(), &request.node_id).await
    {
        return response;
    }
    let node = crate::meat::NodeId(request.node_id);
    // A node that gives an address up because it's going, or unhealthy,
    // can't take one back until its next renewal says it may: its last
    // report, from before it left, would say it could.
    if !matches!(
        request.reason,
        ReleaseReason::Moved | ReleaseReason::Removed | ReleaseReason::Expired
    ) {
        let mut contacts = council.address_contacts().lock().await;
        contacts.mark_unready(&node, request.reason.to_string());
        // A node that couldn't take the address (a probe or `ip` that
        // failed) waits before it's offered one again, longer each time.
        if let ReleaseReason::Unhealthy { detail } = &request.reason {
            contacts.record_failure(&node, detail.clone(), std::time::Instant::now());
        }
    }
    let change = AddressChange::Release {
        name: request.name,
        node,
        generation: request.generation,
        reason: request.reason,
        at_unix_ms: now_unix_ms(),
    };
    match council
        .write_within(
            std::time::Duration::from_secs(3),
            crate::council::RaftRequest::Address(Box::new(change)),
        )
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { .. }) => {
            Json(ReleaseOutcome::AlreadyMoved).into_response()
        }
        Ok(_) => Json(ReleaseOutcome::Released).into_response(),
        Err(error) => refuse(StatusCode::SERVICE_UNAVAILABLE, error.to_string()),
    }
}

/// `GET /v1/addresses` — every failover address, its holder and its last
/// move. The leader also says which nodes could hold each one and why an
/// unheld one is unheld, so a follower passes the request on.
pub(super) async fn addresses_handler(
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
        return Json(AddressListing::default()).into_response();
    };
    let forwarded = headers.contains_key(super::upgrade::UPGRADE_FORWARDED_HEADER);
    let leads = crate::bun::leadership::leads(council).await;
    if !leads && !forwarded {
        return forward_get_to_leader(&state, council, directory.as_deref(), &headers).await;
    }
    let addresses = council
        .read_desired(|desired| desired.addresses.clone())
        .await;
    let node = crate::meat::NodeId(state.node_name.clone().unwrap_or_default());
    let listed = if leads {
        let contacts = council.address_contacts().lock().await;
        listing(
            &addresses,
            Some((&contacts, &node, std::time::Instant::now())),
            now_unix_ms(),
        )
    } else {
        listing(&addresses, None, now_unix_ms())
    };
    Json(listed).into_response()
}

/// `POST /v1/addresses/move` — hand an address over by hand (admin only).
pub(super) async fn address_move_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Some(refused) = refuse_agent(auth.as_deref(), "move") {
        return refused;
    }
    if let Err(resp) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return resp;
    }
    let request: MoveCommand = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(error) => return refuse(StatusCode::BAD_REQUEST, format!("invalid move: {error}")),
    };
    let change = AddressChange::RequestMove {
        name: request.name,
        to: request.to.map(crate::meat::NodeId),
    };
    write_admin_change(
        &state,
        directory.as_deref(),
        &headers,
        "/v1/addresses/move",
        &body,
        change,
    )
    .await
}

/// `POST /v1/addresses/{name}/delete` — remove an address (admin only). A
/// held address is handed back first, then removed.
pub(super) async fn address_delete_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(refused) = refuse_agent(auth.as_deref(), "remove") {
        return refused;
    }
    if let Err(resp) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return resp;
    }
    let name: AddressName = match name.parse() {
        Ok(name) => name,
        Err(error) => return refuse(StatusCode::BAD_REQUEST, format!("{error}")),
    };
    let path = match crate::cluster::http::peer_path(&["v1", "addresses", name.as_str(), "delete"])
    {
        Ok(path) => path,
        Err(error) => return peer_path_refusal(&error),
    };
    write_admin_change(
        &state,
        directory.as_deref(),
        &headers,
        &path,
        "",
        AddressChange::Remove { name },
    )
    .await
}

/// An agent token's move or removal, refused with the command its human
/// runs instead (maintainer, 13 December 2026). An address is the cluster's
/// front door, a platform change: agent proposals cover apps in one
/// namespace, and a person does the rest.
fn refuse_agent(auth: Option<&crate::sesame::auth::AuthContext>, verb: &str) -> Option<Response> {
    let auth = auth?;
    (auth.kind == crate::sesame::types::TokenKind::Agent).then(|| {
        refuse(
            StatusCode::FORBIDDEN,
            format!(
                "an agent token can't {verb} a failover address: it's the cluster's front door, \
                 so a person does it. Draft `relish addresses {verb} NAME` for your human to run"
            ),
        )
    })
}

async fn write_admin_change(
    state: &ApiState,
    directory: Option<&LeaderDirectory>,
    headers: &HeaderMap,
    path: &str,
    body: &str,
    change: AddressChange,
) -> Response {
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "failover addresses live in the cluster's council; this node is standalone",
        );
    };
    if let Some(forwarded) =
        super::upgrade::forward_upgrade_to_leader(state, council, directory, path, headers, body)
            .await
    {
        return forwarded;
    }
    match council
        .write(crate::council::RaftRequest::Address(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => Json(serde_json::json!({ "status": "accepted" })).into_response(),
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not update the cluster: {error}"),
        ),
    }
}

/// How long a forwarded `GET /v1/addresses` may take.
const FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn forward_get_to_leader(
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
            .get(format!("{leader_url}/v1/addresses"))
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
        Ok(Err(error)) => refuse(
            StatusCode::BAD_GATEWAY,
            format!("could not ask the leader for the addresses: {error}"),
        ),
        Err(_) => refuse(
            StatusCode::GATEWAY_TIMEOUT,
            "the leader did not answer in time",
        ),
    }
}
