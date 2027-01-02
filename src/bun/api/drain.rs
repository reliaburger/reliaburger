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
#[serde(deny_unknown_fields)]
pub struct DrainRequest {
    /// How long the drain may take before its status says it timed out;
    /// [`crate::cluster::drain::DEFAULT_TIMEOUT_SECS`] when absent.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Stop the workloads that can't move, leaving their data in place,
    /// and the replicas that wait because no other node can take them.
    #[serde(default)]
    pub force: bool,
    /// Move volume apps cold (#657): each stops, its volume travels, and it
    /// starts on another node. Without it they block the drain.
    #[serde(default)]
    pub move_volumes: bool,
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

/// How many live nodes a refusal names before it says "and N more".
const NAMED_IN_A_REFUSAL: usize = 8;

/// Refuse a node gossip doesn't list as a live member, when this node
/// knows the membership. A typo would otherwise cordon a node that
/// doesn't exist and report success. The refusal names the live nodes: a
/// node's name is what `relish nodes` shows, and `node-1` or `1`, which
/// `relish local` takes for its own VMs, isn't one (#3098).
// `Response` is large, but it is the reply the handler sends as-is.
#[allow(clippy::result_large_err)]
async fn require_member(state: &ApiState, node: &str) -> Result<(), Response> {
    let Some(membership) = &state.membership else {
        return Ok(());
    };
    let mut names: Vec<String> = membership
        .read()
        .await
        .iter()
        .map(|member| member.node_id.0.clone())
        .collect();
    if names.iter().any(|name| name == node) {
        return Ok(());
    }
    names.sort();
    let more = names.len().saturating_sub(NAMED_IN_A_REFUSAL);
    names.truncate(NAMED_IN_A_REFUSAL);
    let mut listed = names.join(", ");
    if more > 0 {
        listed.push_str(&format!(" and {more} more"));
    }
    Err(refuse(
        StatusCode::NOT_FOUND,
        format!("no live node named {node}: the live nodes are {listed} (relish nodes lists them)"),
    ))
}

/// Who is setting a cordon or a drain, which the council records: the
/// caller's name as the audit trail prints it, not its principal id, which
/// stays in the audit record of this request. A node
/// whose API has no tokens yet lets every request through with no
/// principal, and the council would refuse the empty name in words that
/// read like the operator's mistake, so this says what's wrong instead.
// `Response` is large, but it is the reply the handler sends as-is.
#[allow(clippy::result_large_err)]
fn setter(auth: Option<&crate::sesame::auth::AuthContext>) -> Result<String, Response> {
    auth.map(|auth| crate::cluster::cordon::operator_setter(&auth.token_name))
        .ok_or_else(|| {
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
/// and clear the operator's cordon, in one council entry. A cordon another
/// subsystem holds (an upgrade, an OS rollout, a fault) stays, and the
/// answer says so.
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
    // A node that has gone may still hold a cordon to clear, so only a
    // name that is neither a live node nor cordoned is refused: uncordon
    // would otherwise answer a typo with "it takes new work again".
    let desired = council.desired_state().await;
    if !desired.cordons.is_cordoned(&node)
        && !desired.drains.contains_key(&node)
        && let Err(response) = require_member(&state, &node).await
    {
        return response;
    }
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        details: std::collections::BTreeMap::from([("target_node".to_string(), node.clone())]),
        ..crate::bun::audit::AuditNote::default()
    });
    // A no-op when there's nothing to clear, so a retry lands.
    let request = RaftRequest::Uncordon {
        node_id: node.clone(),
        reason: CordonReason::Operator,
    };
    if let Err(response) = write(council, request).await {
        return response;
    }
    cordon_response(council, &node).await
}

/// `POST /v1/nodes/{node}/drain`: cordon the node and move what it runs.
/// Answers with the drain's status as it starts; `GET` follows it.
pub(super) async fn node_drain_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    directory: Option<axum::Extension<LeaderDirectory>>,
    known: Option<axum::Extension<KnownMembers>>,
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
        "timeout {}{}{}",
        crate::cluster::drain_events::duration_words(timeout_secs),
        if request.force { ", forced" } else { "" },
        if request.move_volumes {
            ", moving volumes"
        } else {
            ""
        }
    );
    crate::bun::audit::annotate(crate::bun::audit::AuditNote {
        details: std::collections::BTreeMap::from([
            ("target_node".to_string(), node.clone()),
            ("force".to_string(), request.force.to_string()),
            ("timeout_secs".to_string(), timeout_secs.to_string()),
            (crate::bun::audit::SUMMARY_KEY.to_string(), summary),
            ("move_volumes".to_string(), request.move_volumes.to_string()),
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
        move_volumes: request.move_volumes,
    };
    if let Err(response) = write(council, start).await {
        return response;
    }
    drain_status_response(&state, known.as_deref(), council, &node, now).await
}

/// `GET /v1/nodes/{node}/drain`: where the node's drain stands. Any
/// unscoped token may read it.
pub(super) async fn node_drain_status_handler(
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    known: Option<axum::Extension<KnownMembers>>,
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
    drain_status_response(&state, known.as_deref(), council, &node, unix_now_secs()).await
}

/// What `node` says it runs: its replicas by its fresh report in this
/// node's (the leader's) aggregated reports, and its job chunks, by run,
/// by its answer to the leader's last task sync (#3098). `None` when either is
/// missing for a node that may still be running; nothing for one that has
/// gone (dead, left or retired), which runs nothing. A node with no
/// reporting tree (a test's API) has no reports to wait for.
async fn node_activity(
    state: &ApiState,
    known: Option<&KnownMembers>,
    desired: &crate::council::types::DesiredState,
    node: &str,
) -> Option<crate::cluster::drain::NodeActivity> {
    use crate::cluster::drain::{NodeActivity, NodePresence};
    let Some(aggregated) = &state.aggregated_rx else {
        return Some(NodeActivity::default());
    };
    let node_id = crate::meat::NodeId::new(node);
    let job_chunks = state
        .task_arrays
        .live_chunks_on(&node_id, crate::bun::task_array_leader::leader_term(state))
        .await;
    let presence = match known {
        Some(known) => known.presence(desired, &node_id).await,
        // An API with no roster (a test's) can't tell a dead node from a
        // suspect one: `ApiState::membership` lists the alive ones only.
        // So nothing has gone but a retired node.
        None => NodePresence::of(
            None,
            desired.security_state.crl.retired_nodes.contains_key(node),
        ),
    };
    // Borrowed last, for this one statement: never hold a watch borrow
    // across an await.
    crate::cluster::drain::node_activity(&aggregated.borrow(), &node_id, job_chunks, presence)
}

async fn drain_status_response(
    state: &ApiState,
    known: Option<&KnownMembers>,
    council: &crate::council::CouncilNode,
    node: &str,
    now: u64,
) -> Response {
    let desired = council.desired_state().await;
    let activity = node_activity(state, known, &desired, node).await;
    match crate::cluster::drain::status(&desired, node, now, activity) {
        Some(status) => Json(status).into_response(),
        None => {
            // A name that isn't a node's gets the list of names, not
            // "isn't being drained", which would read as if it were one.
            if let Err(response) = require_member(state, node).await {
                return response;
            }
            refuse(
                StatusCode::NOT_FOUND,
                format!("{node} isn't being drained (relish drain {node} starts one)"),
            )
        }
    }
}
