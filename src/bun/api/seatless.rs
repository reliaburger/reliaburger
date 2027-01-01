//! Reads of council state on a node with no council seat (#3487).
//!
//! A node outside the council, a worker, isn't in Raft. Its copy of the
//! council's state is empty and stays empty, so a handler that answers a
//! read from `council.desired_state()` answers "nothing" there, with a 200:
//! no apps, no policies, no leases. [`SEATLESS_READS`] makes every `GET`
//! route choose what it does on such a node, and
//! [`forward_council_reads`] is the one place that sends the
//! [`SeatlessRead::Forwards`] rows to the leader.

use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::{ApiState, FORWARDED_FOR_USER_HEADER};

/// What a `GET` route does on a node with no council seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeatlessRead {
    /// The route answers from the council's state, so a node with no seat
    /// sends the request to the leader with the caller's own credential
    /// ([`forward_council_reads`]). The leader authorises and filters as
    /// it does when asked directly. A node that can't reach the leader
    /// answers 503, never an empty 200.
    Forwards,
    /// The handler asks the leader, or every node, itself, on any node that
    /// isn't the leader. The text says how.
    AsksItself(&'static str),
    /// The answer is this node's own, on every node. The text says why.
    NodeLocal(&'static str),
    /// Part of the answer still comes from this node's empty copy of the
    /// council's state. The text says which part; #3487 tracks them.
    Gap(&'static str),
}

use SeatlessRead::{AsksItself, Forwards, Gap, NodeLocal};

const OWN_AGENT: SeatlessRead = NodeLocal("what this node's own agent runs");
const OWN_STORE: SeatlessRead = NodeLocal("this node's own metrics, logs or files");
const LEADER_ONLY: SeatlessRead =
    NodeLocal("node-to-node, and only the leader answers it: any other node says 503");
const AS_THE_NODE: SeatlessRead =
    AsksItself("asks the leader or every node with the node's token, and filters for the caller");
const AS_THE_CALLER: SeatlessRead =
    AsksItself("forwards to the leader with the caller's credential");
const NO_SESSION: &str = "a browser session is this node's own, so the request can't be passed on";

/// Every `GET` route in [`crate::bun::authz::ROUTE_MATRIX`], with what it
/// does on a node with no council seat. A route with no row here fails
/// `every_read_says_what_it_does_without_a_council_seat`.
pub(crate) const SEATLESS_READS: &[(&str, SeatlessRead)] = &[
    ("/v1/health", NodeLocal("this node's own liveness")),
    ("/v1/version", NodeLocal("this node's own build")),
    (
        "/v1/identity/jwks",
        Gap("503: the security view a worker fetches leaves the signing keys out"),
    ),
    (
        "/ui/static/{*path}",
        NodeLocal("assets built into the binary"),
    ),
    (
        "/v1/cluster/ca",
        NodeLocal("the CA certificates, which every node holds in its security view"),
    ),
    ("/v1/cluster/master-key", LEADER_ONLY),
    ("/ui/login", NodeLocal("a static page")),
    (
        "/",
        Gap("the node table counts no apps; and see /ui/gitops"),
    ),
    (
        "/ui/app/{app}/{namespace}",
        Gap("the environment and the chart choice; and see /ui/gitops"),
    ),
    ("/ui/node/{name}", AS_THE_NODE),
    ("/ui/gitops", Gap(NO_SESSION)),
    ("/ui/fragment/apps", AS_THE_NODE),
    ("/ui/fragment/batches", Gap(NO_SESSION)),
    ("/ui/fragment/nodes", Gap(NO_SESSION)),
    ("/ui/fragment/summary", AS_THE_NODE),
    ("/ui/fragment/alerts", OWN_STORE),
    ("/ui/fragment/app/{app}/{namespace}/instances", AS_THE_NODE),
    ("/ui/app/{app}/{namespace}/env", OWN_AGENT),
    ("/ui/proposals", Gap(NO_SESSION)),
    ("/ui/proposal/{id}", Gap(NO_SESSION)),
    (
        "/v1/status",
        Gap("instances are this node's own, but its job runs are missing"),
    ),
    ("/v1/apps", Forwards),
    ("/v1/apps/{app}/{namespace}/spec", AS_THE_NODE),
    ("/v1/readiness", NodeLocal("this node's own readiness")),
    ("/v1/jobs", Forwards),
    ("/v1/jobs/definitions", Forwards),
    ("/v1/events", AS_THE_NODE),
    (
        "/v1/audit",
        NodeLocal("this node's own log; ?cluster=true asks every node as the caller"),
    ),
    ("/v1/ws/events", AS_THE_NODE),
    (
        "/v1/ws/logs/{app}/{namespace}",
        Gap("a follow finds no placements and stays silent"),
    ),
    (
        "/v1/status/{app}/{namespace}",
        Gap("instances are this node's own, but a job's name or run-N isn't found"),
    ),
    (
        "/v1/top",
        Gap("usage is this node's own, but its job runs are missing"),
    ),
    (
        "/v1/logs/{app}/{namespace}",
        Gap("captures are this node's own, but follow=true is silent and run-N isn't found"),
    ),
    (
        "/v1/logs/entries/{app}/{namespace}",
        Gap("entries are this node's own, but run-N isn't found"),
    ),
    (
        "/v1/logs/query/{app}/{namespace}",
        Gap("asks every node, but can't warn that a placed node is down"),
    ),
    ("/v1/ws/exec/{app}/{namespace}", OWN_AGENT),
    ("/v1/port-forward/{app}/{namespace}", OWN_AGENT),
    ("/v1/ws/port-forward/{app}/{namespace}", OWN_AGENT),
    ("/v1/cluster/security-view", LEADER_ONLY),
    (
        "/v1/capabilities",
        NodeLocal("what this node itself can do"),
    ),
    ("/v1/capabilities/cluster", AS_THE_NODE),
    ("/v1/diagnostics", NodeLocal("this node's own health")),
    ("/v1/diagnostics/apps", AS_THE_NODE),
    ("/v1/diagnostics/rollouts", AS_THE_NODE),
    ("/v1/test/leases/{id}", AS_THE_CALLER),
    ("/v1/cluster/nodes", Forwards),
    ("/v1/cluster/summary", AS_THE_NODE),
    (
        "/v1/cluster/summary/node",
        NodeLocal("this node's share of the summary, which the node asked collects"),
    ),
    ("/v1/cluster/summary/leader", LEADER_ONLY),
    ("/v1/cluster/capacity", AS_THE_NODE),
    (
        "/v1/nodes/{node}/relay/{*path}",
        NodeLocal("passes the request to the node it names"),
    ),
    (
        "/v1/cluster/council",
        NodeLocal("this node's own view of the council, which `relish council` asks of every node"),
    ),
    ("/v1/upgrade/status", NodeLocal("this node's own upgrade")),
    ("/v1/upgrade/cluster", Forwards),
    ("/v1/os/boot-logs", OWN_STORE),
    ("/v1/os/settings", AS_THE_NODE),
    ("/v1/os/rollout", Forwards),
    ("/v1/acme", AS_THE_CALLER),
    ("/v1/addresses", AS_THE_CALLER),
    ("/v1/resilience", AS_THE_CALLER),
    ("/v1/moves", AS_THE_NODE),
    ("/v1/moves/{id}/volumes", OWN_AGENT),
    ("/v1/moves/{id}/volumes/chunk", OWN_AGENT),
    ("/v1/rehearsals", Forwards),
    ("/v1/standby/stream", OWN_AGENT),
    ("/v1/gitops", Forwards),
    ("/v1/policies", Forwards),
    ("/v1/policies/audit", Forwards),
    ("/v1/leases", Forwards),
    ("/v1/proposals", Forwards),
    ("/v1/proposals/{id}", Forwards),
    ("/v1/chaos/status", Forwards),
    ("/v1/snapshots/{namespace}/{app}", AS_THE_NODE),
    ("/v1/volumes", OWN_AGENT),
    ("/v1/fault", OWN_AGENT),
    ("/v1/fault/attempts", OWN_AGENT),
    ("/v1/resolve", OWN_AGENT),
    ("/v1/resolve/{name}", OWN_AGENT),
    ("/v1/routes", OWN_AGENT),
    ("/v1/metrics", OWN_STORE),
    ("/v1/metrics/summary", OWN_STORE),
    ("/v1/metrics/keys", OWN_STORE),
    ("/v1/metrics/rollup", OWN_STORE),
    ("/v1/metrics/rollup/owned", OWN_STORE),
    ("/v1/metrics/rollup/reporters", OWN_STORE),
    (
        "/v1/metrics/cluster",
        Gap("finds no council node to ask and reads its own rollups"),
    ),
    (
        "/v1/metrics/app/{app}/{namespace}",
        Gap("finds no placements, so shows only this node's instances"),
    ),
    (
        "/v1/metrics/app/{app}/{namespace}/chart",
        Gap("finds no placements, so shows only this node's instances"),
    ),
    ("/v1/alerts", OWN_STORE),
    ("/v1/logs/sql", OWN_STORE),
    ("/v1/logs/archive", OWN_STORE),
    ("/v1/logs/archive/{name}", OWN_STORE),
    ("/v1/deploys/active", Forwards),
    ("/v1/deploys/operations", Forwards),
    (
        "/v1/deploys/history/{app}",
        Gap("asks every node for the history, but the rollout fields are empty"),
    ),
    ("/v1/placements/{node_id}", LEADER_ONLY),
    ("/v1/nodes/{node}/drain", AS_THE_CALLER),
    ("/v1/images", AS_THE_NODE),
    ("/v1/batch/{id}", AS_THE_CALLER),
    ("/v1/batch/summaries", AS_THE_CALLER),
    ("/v1/batch/array/{id}/local/results", OWN_AGENT),
    ("/v1/batch/array/{id}/local/tasks/{index}/logs", OWN_AGENT),
    ("/v1/batch/{id}/results", AS_THE_CALLER),
    ("/v1/batch/{id}/tasks/{index}/logs", AS_THE_CALLER),
    (
        "/v1/build/{id}",
        Gap("a build this node neither took nor ran isn't found"),
    ),
    (
        "/v1/token/list",
        NodeLocal("the tokens, which every node holds in its security view"),
    ),
    ("/v1/join-token/list", AS_THE_CALLER),
    ("/v1/secret/public-key", AS_THE_CALLER),
];

/// What `path`, an axum route pattern, does as a `GET` on a node with no
/// council seat, if the table knows it.
pub(crate) fn seatless_read(path: &str) -> Option<SeatlessRead> {
    SEATLESS_READS
        .iter()
        .find(|(listed, _)| *listed == path)
        .map(|(_, read)| *read)
}

/// Whether this node sits on the council, as a voter or a learner: Raft's
/// membership names it. A node it doesn't name holds no copy of the
/// council's state worth reading.
pub(crate) fn has_council_seat(council: &crate::council::CouncilNode) -> bool {
    let metrics = council.metrics();
    let metrics = metrics.borrow();
    metrics
        .membership_config
        .membership()
        .get_node(&metrics.id)
        .is_some()
}

/// The council of a node that has no seat on it, for a write that checks the
/// request against the council's state before it forwards: such a node
/// holds none of that state, so it forwards first and the leader checks.
/// `None` on a node with a seat, which checks against its own copy, and on a
/// node with no council.
pub(crate) fn council_without_a_seat(
    state: &ApiState,
) -> Option<&std::sync::Arc<crate::council::CouncilNode>> {
    state
        .council
        .as_ref()
        .filter(|council| !has_council_seat(council))
}

/// Send a [`SeatlessRead::Forwards`] read to the leader when this node has
/// no council seat, with the caller's own credential and nothing of the
/// node's, so the leader decides what the caller may see. A node with a
/// seat, or with no council at all, answers itself.
///
/// A request a node passed on for a person and didn't mark as forwarded to
/// the leader came through the node relay, whose caller asked for this
/// node's own answer: it gets that.
pub(super) async fn forward_council_reads(
    State(state): State<ApiState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(council) = state.council.as_deref() else {
        return next.run(request).await;
    };
    // axum answers HEAD with the GET handler, so it is the same route.
    let forwards = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|matched| seatless_read(matched.as_str()))
        == Some(Forwards);
    let relayed = request.headers().contains_key(FORWARDED_FOR_USER_HEADER)
        && !request
            .headers()
            .contains_key(super::LEADER_FORWARDED_HEADER);
    if !forwards || relayed || has_council_seat(council) {
        return next.run(request).await;
    }
    let path = request
        .uri()
        .path_and_query()
        .map_or_else(|| request.uri().path(), |path| path.as_str());
    crate::bun::batch::forward_get_to_leader(&state, council, path, request.headers())
        .await
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::authz::{Method, ROUTE_MATRIX};

    /// The line this table holds: a new `GET` route can't be mounted
    /// without saying what it does on a node with no council seat. Its
    /// author reads the handler: if it answers from `council.desired_state()`
    /// or anything else only a council node holds, it is `Forwards`.
    #[test]
    fn every_read_says_what_it_does_without_a_council_seat() {
        let reads: Vec<&str> = ROUTE_MATRIX
            .iter()
            .filter(|route| route.method == Method::Get)
            .map(|route| route.path)
            .collect();
        let unlisted: Vec<&&str> = reads
            .iter()
            .filter(|path| seatless_read(path).is_none())
            .collect();
        assert!(
            unlisted.is_empty(),
            "no row in SEATLESS_READS for {unlisted:?}: say Forwards if the handler reads the \
             council's state, or why the answer is this node's own"
        );
        for (index, (path, read)) in SEATLESS_READS.iter().enumerate() {
            assert!(
                reads.contains(path),
                "SEATLESS_READS names GET {path}, which the matrix doesn't have"
            );
            assert!(
                SEATLESS_READS[..index].iter().all(|(seen, _)| seen != path),
                "SEATLESS_READS names GET {path} twice"
            );
            let (NodeLocal(text) | AsksItself(text) | Gap(text)) = read else {
                continue;
            };
            assert!(!text.is_empty(), "GET {path} gives no reason");
        }
    }

    /// The layer forwards a route only where the auth layer has already run:
    /// a public route would be forwarded for a caller nobody checked.
    #[test]
    fn no_public_route_forwards() {
        for (path, read) in SEATLESS_READS {
            if *read == Forwards {
                assert_ne!(
                    crate::bun::authz::required_principal(Method::Get, path),
                    Some(crate::bun::authz::RoutePrincipal::Public),
                    "GET {path}"
                );
            }
        }
    }
}
