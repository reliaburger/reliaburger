//! Cold moves (#657): the operator's commands, the listing, and the nodes'
//! reports to the leader.
//!
//! A request is admitted by the council, against desired state, so the API
//! only resolves which replica the operator means. Reports are the nodes'
//! own, under their service identity, and live in the leader's memory.

use super::*;

use crate::moves::node::NodeReports;
use crate::moves::{MoveChange, MoveCommand, MoveId, MoveListing, MoveRecord, Replica};

fn refuse(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": error.into() }))).into_response()
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Which replica a move command means: the one named, or the app's only one.
fn resolve_replica(
    desired: &crate::council::types::DesiredState,
    command: &MoveCommand,
) -> Result<(Replica, crate::meat::NodeId), String> {
    let app = crate::meat::types::AppId::new(&command.app, &command.namespace);
    let placements = desired
        .scheduling
        .get(&app)
        .filter(|placements| !placements.is_empty())
        .ok_or_else(|| format!("app {app} has no replica placed anywhere"))?;
    let placement = match command.replica {
        Some(ordinal) => placements
            .iter()
            .find(|placement| placement.ordinal == ordinal)
            .ok_or_else(|| format!("app {app} has no replica {ordinal}"))?,
        None if placements.len() == 1 => &placements[0],
        None => {
            let mut replicas: Vec<String> = placements
                .iter()
                .map(|placement| format!("{} on {}", placement.ordinal, placement.node_id))
                .collect();
            replicas.sort();
            return Err(format!(
                "app {app} has {} replicas ({}); name one with --replica",
                placements.len(),
                replicas.join(", ")
            ));
        }
    };
    Ok((
        Replica {
            app,
            ordinal: placement.ordinal,
        },
        placement.node_id.clone(),
    ))
}

/// Whether gossip knows `node` as a live member. A node with no membership
/// view (a test harness) admits any name; the council still refuses a
/// retired one.
async fn is_member(state: &ApiState, node: &crate::meat::NodeId) -> bool {
    let Some(membership) = &state.membership else {
        return true;
    };
    membership
        .read()
        .await
        .iter()
        .any(|member| &member.node_id == node)
}

/// `POST /v1/moves` — move one replica to another node (admin only).
pub(super) async fn move_request_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let command: MoveCommand = match serde_json::from_str(&body) {
        Ok(command) => command,
        Err(error) => return refuse(StatusCode::BAD_REQUEST, format!("invalid move: {error}")),
    };
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "moves need a cluster; this node is standalone",
        );
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        "/v1/moves",
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let resolved = council
        .read_desired(|desired| resolve_replica(desired, &command))
        .await;
    let (replica, source) = match resolved {
        Ok(resolved) => resolved,
        Err(reason) => return refuse(StatusCode::CONFLICT, reason),
    };
    let target = crate::meat::NodeId(command.to.clone());
    if !is_member(&state, &target).await {
        return refuse(
            StatusCode::CONFLICT,
            format!("node {target} isn't a member of this cluster"),
        );
    }
    let requested_by = auth
        .as_deref()
        .map_or_else(|| "operator".to_string(), |auth| auth.token_name.clone());
    let change = MoveChange::Request {
        replica: replica.clone(),
        source,
        target,
        mode: command.mode,
        requested_by,
        at_unix_ms: now_unix_ms(),
    };
    match council
        .write(crate::council::RaftRequest::Move(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => {
            let record = council
                .read_desired(|desired| desired.moves.live_for(&replica).cloned())
                .await;
            match record {
                Some(record) => Json(record).into_response(),
                None => refuse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the move was committed but isn't in flight any more; see `relish move status`",
                ),
            }
        }
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not record the move: {error}"),
        ),
    }
}

/// `GET /v1/moves` — every move in flight and the last ones that ended,
/// newest first.
pub(super) async fn moves_handler(State(state): State<ApiState>) -> Response {
    let Some(council) = &state.council else {
        return Json(MoveListing { moves: Vec::new() }).into_response();
    };
    let mut moves: Vec<MoveRecord> = council
        .read_desired(|desired| desired.moves.records.values().cloned().collect())
        .await;
    moves.reverse();
    Json(MoveListing { moves }).into_response()
}

/// `POST /v1/moves/{id}/cancel` — cancel a move before activation (admin
/// only). After activation the target's copy is the current one, and the
/// council refuses.
pub(super) async fn move_cancel_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let id: MoveId = match id.parse() {
        Ok(id) => id,
        Err(reason) => return refuse(StatusCode::BAD_REQUEST, reason),
    };
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "moves need a cluster; this node is standalone",
        );
    };
    let path = format!("/v1/moves/{id}/cancel");
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &path,
        &headers,
        "",
    )
    .await
    {
        return forwarded;
    }
    let by = auth
        .as_deref()
        .map_or_else(|| "an operator".to_string(), |auth| auth.token_name.clone());
    let change = MoveChange::Cancel {
        id,
        reason: format!("cancelled by {by}"),
        at_unix_ms: now_unix_ms(),
    };
    match council
        .write(crate::council::RaftRequest::Move(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => Json(serde_json::json!({ "status": "cancelled", "id": id })).into_response(),
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not cancel the move: {error}"),
        ),
    }
}

/// `POST /v1/moves/{id}/resolve` — release a move's hold on its replica
/// after activation (admin only): a move that needs recovery, or one stuck
/// waiting on its target. The replica stays where it's placed, and ordinary
/// scheduling takes it from there.
pub(super) async fn move_resolve_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let id: MoveId = match id.parse() {
        Ok(id) => id,
        Err(reason) => return refuse(StatusCode::BAD_REQUEST, reason),
    };
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "moves need a cluster; this node is standalone",
        );
    };
    let path = format!("/v1/moves/{id}/resolve");
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &path,
        &headers,
        "",
    )
    .await
    {
        return forwarded;
    }
    let by = auth
        .as_deref()
        .map_or_else(|| "an operator".to_string(), |auth| auth.token_name.clone());
    let change = MoveChange::Resolve {
        id,
        reason: format!("resolved by {by}"),
        at_unix_ms: now_unix_ms(),
    };
    match council
        .write(crate::council::RaftRequest::Move(Box::new(change)))
        .await
    {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            refuse(StatusCode::CONFLICT, reason)
        }
        Ok(_) => Json(serde_json::json!({ "status": "released", "id": id })).into_response(),
        Err(error) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("could not resolve the move: {error}"),
        ),
    }
}

/// `POST /v1/moves/report` — a node tells the leader what it has done
/// about its moves. A node speaks only for itself.
pub(super) async fn move_report_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    peer: Option<axum::Extension<crate::sesame::renewal::TlsPeerCertificate>>,
    State(state): State<ApiState>,
    Json(posted): Json<NodeReports>,
) -> Response {
    // A credential-free development cluster has no service token to send;
    // its nodes report unauthenticated, as rollout failures do, and the
    // leader's plan still takes a report only from the move's own source or
    // target.
    let credential_free =
        super::internal::credential_free_development_cluster(auth.as_deref(), &state).await;
    if !credential_free && let Err(response) = crate::sesame::auth::require_system(auth.as_deref())
    {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "not running in cluster mode",
        );
    };
    if let Err(response) =
        super::addresses::authorise_node(&state, council, peer.as_deref(), &posted.node).await
    {
        return response;
    }
    if posted
        .reports
        .iter()
        .any(|report| report.node().0 != posted.node)
    {
        return refuse(
            StatusCode::FORBIDDEN,
            "a move report must name the node that sends it",
        );
    }
    if !crate::bun::leadership::leads(council).await {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "move reports go to the current leader",
        );
    }
    // Keep only what a move that holds a replica can use, from the node its
    // kind must come from; anything else is refused, not stored.
    let records: Vec<MoveRecord> = council
        .read_desired(|desired| {
            desired
                .moves
                .records
                .values()
                .filter(|record| desired.moves.holds(&record.replica))
                .cloned()
                .collect()
        })
        .await;
    // A report about a move that has just ended, or from a node that isn't
    // the move's source (`Fenced`) or target (the rest), is dropped on its
    // own; the rest of the batch still counts.
    let total = posted.reports.len();
    let useful: Vec<_> = posted
        .reports
        .into_iter()
        .filter(|report| {
            records.iter().any(|record| {
                record.id == report.id() && crate::bun::moves::report_fits(report, record)
            })
        })
        .collect();
    let kept = useful.len();
    let mut reports = council.move_reports().lock().await;
    reports.extend(useful);
    crate::bun::moves::prune_reports(&mut reports, &records);
    Json(serde_json::json!({
        "status": "accepted",
        "kept": kept,
        "dropped": total - kept,
    }))
    .into_response()
}
