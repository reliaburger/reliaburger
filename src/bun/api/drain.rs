//! Node maintenance routes (#656): cordon, drain and uncordon a node, and
//! read a drain's status.
//!
//! The three writes act on a node's ability to take work, so they need an
//! unscoped `Admin` (`authorize_cluster_admin`), like decommissioning, and
//! go to the leader, which writes them to the council. The status read goes
//! to the leader too: a drain is done only once the drained node's own
//! report shows what moved has stopped, and the leader holds the reports.

use super::*;
use crate::cluster::cordon::CordonReason;
use crate::council::{CouncilResponse, RaftRequest};

/// The body of `POST /v1/nodes/{node}/drain`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DrainRequest {
    /// How long the drain may take before its status says it timed out;
    /// [`crate::cluster::drain::DEFAULT_TIMEOUT_SECS`] when absent.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Stop the workloads that can't move, leaving their data in place.
    #[serde(default)]
    pub force: bool,
}

fn refuse(status: StatusCode, message: impl Into<String>) -> Response {
    let message: String = message.into();
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Refuse a node gossip doesn't list as a live member, when this node
/// knows the membership. A typo would otherwise cordon a node that
/// doesn't exist and report success.
// `Response` is large, but it is the reply the handler sends as-is.
#[allow(clippy::result_large_err)]
async fn require_member(state: &ApiState, node: &str) -> Result<(), Response> {
    let Some(membership) = &state.membership else {
        return Ok(());
    };
    if membership
        .read()
        .await
        .iter()
        .any(|member| member.node_id.0 == node)
    {
        return Ok(());
    }
    Err(refuse(
        StatusCode::NOT_FOUND,
        format!("no live node named {node} (relish nodes lists them)"),
    ))
}

/// Who is setting a cordon or a drain, which the council records. A node
/// whose API has no tokens yet lets every request through with no
/// principal, and the council would refuse the empty name in words that
/// read like the operator's mistake, so this says what's wrong instead.
// `Response` is large, but it is the reply the handler sends as-is.
#[allow(clippy::result_large_err)]
fn setter(auth: Option<&crate::sesame::auth::AuthContext>) -> Result<String, Response> {
    auth.map(|auth| auth.principal_id.clone()).ok_or_else(|| {
        refuse(
            StatusCode::UNAUTHORIZED,
            "a cordon or drain records who set it, and this node's API has no API tokens yet, \
             so there's no one to name: create the cluster's first token and use it",
        )
    })
}

/// Write one request to the council, mapping its answer to a response.
// `Response` is large, but it is the reply the handler sends as-is.
#[allow(clippy::result_large_err)]
async fn write(
    council: &crate::council::CouncilNode,
    request: RaftRequest,
) -> Result<(), Response> {
    match tokio::time::timeout(std::time::Duration::from_secs(10), council.write(request)).await {
        Ok(Ok(CouncilResponse::Refused { reason })) => Err(refuse(StatusCode::CONFLICT, reason)),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(refuse(StatusCode::SERVICE_UNAVAILABLE, error.to_string())),
        Err(_) => Err(refuse(
            StatusCode::GATEWAY_TIMEOUT,
            "the council didn't answer in time; the outcome is unknown, so repeat the command",
        )),
    }
}

/// The cordon record's marks on `node`, as readers show them.
async fn cordon_response(council: &crate::council::CouncilNode, node: &str) -> Response {
    let desired = council.desired_state().await;
    Json(serde_json::json!({
        "node": node,
        "cordoned": desired.cordons.is_cordoned(node),
        "cordoned_by": desired.cordons.of_node(node),
    }))
    .into_response()
}

/// `POST /v1/nodes/{node}/cordon`: keep new work off a node. What it runs
/// stays.
pub(super) async fn node_cordon_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(node): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "cordons need a council");
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &format!("/v1/nodes/{node}/cordon"),
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    if let Err(response) = require_member(&state, &node).await {
        return response;
    }
    let set_by = match setter(auth.as_deref()) {
        Ok(set_by) => set_by,
        Err(response) => return response,
    };
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        details: std::collections::BTreeMap::from([("target_node".to_string(), node.clone())]),
        ..crate::bun::audit::AuditNote::default()
    });
    // The time comes from this node's clock: the forward above means this
    // node leads, as `DecommissionNode`'s stamp does.
    let request = RaftRequest::Cordon {
        node_id: node.clone(),
        reason: CordonReason::Operator,
        set_by,
        set_at_unix_ms: crate::testkit::lease::now_unix_millis(),
    };
    if let Err(response) = write(council, request).await {
        return response;
    }
    cordon_response(council, &node).await
}

/// `POST /v1/nodes/{node}/uncordon`: end the node's drain, if it has one,
/// and clear the operator's cordon. A cordon another subsystem holds (an
/// upgrade, an OS rollout, a fault) stays, and the answer says so.
pub(super) async fn node_uncordon_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(node): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "cordons need a council");
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &format!("/v1/nodes/{node}/uncordon"),
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        details: std::collections::BTreeMap::from([("target_node".to_string(), node.clone())]),
        ..crate::bun::audit::AuditNote::default()
    });
    // Both are no-ops when there's nothing to clear, so a retry lands.
    for request in [
        RaftRequest::DrainEnd {
            node_id: node.clone(),
        },
        RaftRequest::Uncordon {
            node_id: node.clone(),
            reason: CordonReason::Operator,
        },
    ] {
        if let Err(response) = write(council, request).await {
            return response;
        }
    }
    cordon_response(council, &node).await
}

/// `POST /v1/nodes/{node}/drain`: cordon the node and move what it runs.
/// Answers with the drain's status as it starts; `GET` follows it.
pub(super) async fn node_drain_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    Path(node): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(response) = authorize_cluster_admin(&state, auth.as_deref()).await {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "drains need a council");
    };
    if let Some(forwarded) = super::upgrade::forward_upgrade_to_leader(
        &state,
        council,
        directory.as_deref(),
        &format!("/v1/nodes/{node}/drain"),
        &headers,
        &body,
    )
    .await
    {
        return forwarded;
    }
    let request: DrainRequest = if body.trim().is_empty() {
        DrainRequest::default()
    } else {
        match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return refuse(StatusCode::BAD_REQUEST, format!("invalid request: {error}"));
            }
        }
    };
    if let Err(response) = require_member(&state, &node).await {
        return response;
    }
    let set_by = match setter(auth.as_deref()) {
        Ok(set_by) => set_by,
        Err(response) => return response,
    };
    let timeout_secs = request
        .timeout_secs
        .unwrap_or(crate::cluster::drain::DEFAULT_TIMEOUT_SECS);
    // The record's message says what was asked, so the timeline reads
    // without opening the record (#659).
    let summary = format!(
        "timeout {}{}",
        crate::cluster::drain_events::duration_words(timeout_secs),
        if request.force { ", forced" } else { "" }
    );
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        details: std::collections::BTreeMap::from([
            ("target_node".to_string(), node.clone()),
            ("force".to_string(), request.force.to_string()),
            ("timeout_secs".to_string(), timeout_secs.to_string()),
            (crate::bun::audit::SUMMARY_KEY.to_string(), summary),
        ]),
        ..crate::bun::audit::AuditNote::default()
    });
    let now = unix_now_secs();
    let start = RaftRequest::DrainStart {
        node_id: node.clone(),
        set_by,
        started_at_unix_secs: now,
        timeout_secs,
        force: request.force,
    };
    if let Err(response) = write(council, start).await {
        return response;
    }
    drain_status_response(&state, council, &node, now).await
}

/// `GET /v1/nodes/{node}/drain`: where the node's drain stands. Any
/// unscoped token may read it.
pub(super) async fn node_drain_status_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path(node): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::ReadOnly)
    {
        return response;
    }
    // It names every app on the node, whatever its namespace.
    if let Err(response) = crate::sesame::auth::require_unscoped(auth.as_deref()) {
        return response;
    }
    let Some(council) = &state.council else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "drains need a council");
    };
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
            &format!("/v1/nodes/{node}/drain"),
            &headers,
        )
        .await;
    }
    drain_status_response(&state, council, &node, unix_now_secs()).await
}

/// What `node` runs, by its fresh report in this node's (the leader's)
/// aggregated reports. `None` when there's no fresh report from a node that
/// is still a member; empty for one that has left, which runs nothing. A
/// node with no reporting tree (a test's API) has no reports to wait for.
async fn node_runs(
    state: &ApiState,
    node: &str,
) -> Option<Vec<crate::cluster::drain::DrainWorkload>> {
    let Some(aggregated) = &state.aggregated_rx else {
        return Some(Vec::new());
    };
    let node_id = crate::meat::NodeId::new(node);
    // Copied out in one statement: never hold a watch borrow across an await.
    let reported = {
        let reports = aggregated.borrow();
        reports
            .reports
            .get(&node_id)
            .filter(|_| reports.report_is_fresh(&node_id))
            .map(|report| {
                report
                    .running_apps
                    .iter()
                    .map(|instance| crate::cluster::drain::DrainWorkload {
                        app: crate::meat::types::AppId::new(
                            &instance.app_name,
                            &instance.namespace,
                        ),
                        ordinal: instance.instance_id,
                    })
                    .collect::<Vec<_>>()
            })
    };
    if reported.is_some() {
        return reported;
    }
    // The API's membership lists live members only.
    let member = match &state.membership {
        Some(membership) => membership
            .read()
            .await
            .iter()
            .any(|member| member.node_id == node_id),
        None => true,
    };
    (!member).then(Vec::new)
}

async fn drain_status_response(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    node: &str,
    now: u64,
) -> Response {
    let desired = council.desired_state().await;
    let runs = node_runs(state, node).await;
    match crate::cluster::drain::status(&desired, node, now, runs) {
        Some(status) => Json(status).into_response(),
        None => refuse(
            StatusCode::NOT_FOUND,
            format!("{node} isn't being drained (relish drain {node} starts one)"),
        ),
    }
}
