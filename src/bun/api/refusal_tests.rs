//! Promise 9 of 1.0 (#3420): nothing changes without a valid token, and
//! nothing an agent proposes happens until a person, or a policy a person
//! wrote, approves it.
//!
//! The first test calls every row of [`crate::bun::authz::ROUTE_MATRIX`]
//! through the real router and the real token check, as every kind of
//! caller that must not get its way: no token, a broken one, one for
//! another namespace or too low a role, an agent's, a node's certificate
//! with no token, a person's token on a node's row and another cluster's
//! credentials. After each call it compares the cluster with what it was
//! before the call. A refusal that changed something is a failure.
//!
//! The cases are generated from the matrix, so a new route is called by
//! every caller the day it's mounted. The row's own caller then sends the
//! same request, to show it was one worth refusing ([`CONTROL_STOPS`]).
//! What can't be asserted is listed in [`EXCEPTIONS`], with the reason,
//! and the test fails if an entry names a row the matrix no longer has.
//!
//! `api::permission_tests::every_route_refuses_callers_below_its_principal`
//! asks a narrower question with identities injected past the token check.
//! This one mints real tokens and sends them as `Authorization` headers.
//!
//! The second test takes proposals through the ways an approval could go
//! wrong, with the same comparison around each step.
//!
//! PROMISE 13 GOES HERE. "One team's secrets stay with that team" is the
//! other half of #3420. It needs #3409, which isn't merged, so none of it
//! is tested yet. Its tests belong in a module beside this one, on the
//! same [`Cluster`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;

use super::*;
use crate::bun::agent::BunAgent;
use crate::bun::authz::{Method, ROUTE_MATRIX, Route, RoutePrincipal};
use crate::grill::mock::MockGrill;
use crate::grill::port::PortAllocator;
use crate::sesame::renewal::TlsPeerCertificate;
use crate::sesame::token::create_token;
use crate::sesame::types::{ApiRole, ApiToken, TokenKind, TokenScope};

/// The namespace every request targets, and the one the wrong-namespace
/// token is scoped to.
const NAMESPACE: &str = "default";
const OTHER_NAMESPACE: &str = "elsewhere";

/// A string every seeded thing in `default` carries somewhere: an app's
/// name, image and environment, a proposal's reason, a fault's reason, a
/// task array's name. It can't turn up in an answer by accident, so an
/// answer to another namespace's token that contains it has shown that
/// token something of `default`'s.
const MARKER: &str = "p9-default-marker";
/// The app in `default` named after the marker, and the one the seeded
/// fault is on.
const MARKER_APP: &str = "p9-default-marker-app";
/// The node the catalogue says `api`'s service runs on, and the host of
/// `api`'s ingress route. A service that isn't found is answered with the
/// name that was asked for, so the marker is in where the service runs and
/// not in what it is called.
const MARKER_NODE: &str = "p9-default-marker-node";
const MARKER_HOST: &str = "p9-default-marker.example";
/// The host the marker app asks an ACME certificate for.
const MARKER_ACME_HOST: &str = "p9-default-marker-acme.example";
/// An app in `default` with a volume, which a move is in flight for.
const MARKER_VOLUME_APP: &str = "p9-default-marker-db";
/// An app in `default` that GitOps owns.
const MARKER_GITOPS_APP: &str = "p9-default-marker-gitops";
/// The neighbour's own app, in `default`. Nothing about it carries the
/// marker, and no request in the matrix is about it.
const OWN_APP: &str = "own";

/// Header the test's outermost layer reads to attach a TLS client
/// certificate to a request, as the connection layer does after a
/// handshake (`sesame::connection`). Tokens are never injected: they go in
/// the `Authorization` header and through the real middleware.
const PEER_HEADER: &str = "x-test-tls-peer";
const HOME_PEER: &str = "home";
const FOREIGN_PEER: &str = "foreign";

/// A caller that must not get its way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CallerKind {
    /// No `Authorization` header at all.
    NoToken,
    /// A bearer that isn't shaped like a token.
    Nonsense,
    /// A well-formed token the cluster never issued.
    NeverIssued,
    /// An admin token past its expiry.
    Expired,
    /// An admin token revoked through the API.
    Revoked,
    /// The old secret of a rotated admin token, past its grace period.
    RotatedOut,
    /// An admin token scoped to another namespace.
    OtherNamespace,
    /// A read-only token scoped to one app in another namespace, which is
    /// what a workload's own identity token is.
    WorkloadScoped,
    /// A Deployer's token scoped to one other app in the same namespace:
    /// the neighbour. Every request is about somebody else's app.
    NeighbourApp,
    /// The neighbour with an app scope and no namespace scope.
    NeighbourAppOnly,
    /// A deployer's token, on the rows that need an admin.
    TooLowRole,
    /// A read-only token.
    ReadOnly,
    /// An agent's token, granted the deployer role.
    Agent,
    /// A node's TLS certificate and no token.
    NodeCertificateAlone,
    /// A person's admin token on a row only nodes may call.
    UserTokenOnNodeRoute,
    /// Another cluster's node certificate and its service token.
    ForeignCluster,
}

impl CallerKind {
    const ALL: [CallerKind; 16] = [
        CallerKind::NoToken,
        CallerKind::Nonsense,
        CallerKind::NeverIssued,
        CallerKind::Expired,
        CallerKind::Revoked,
        CallerKind::RotatedOut,
        CallerKind::OtherNamespace,
        CallerKind::WorkloadScoped,
        CallerKind::NeighbourApp,
        CallerKind::NeighbourAppOnly,
        CallerKind::TooLowRole,
        CallerKind::ReadOnly,
        CallerKind::Agent,
        CallerKind::NodeCertificateAlone,
        CallerKind::UserTokenOnNodeRoute,
        CallerKind::ForeignCluster,
    ];
}

/// The callers whose token is scoped to somewhere other than what the
/// requests are about: two from another namespace, and two neighbours.
const SCOPED_CALLERS: [CallerKind; 4] = [
    CallerKind::OtherNamespace,
    CallerKind::WorkloadScoped,
    CallerKind::NeighbourApp,
    CallerKind::NeighbourAppOnly,
];

/// What must happen when a caller of one kind calls one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expectation {
    /// Refused with exactly this status, and nothing changed.
    Refused(StatusCode),
    /// The caller may read this row, perhaps a filtered view of it. Any
    /// status, and nothing changed.
    Answers,
    /// An agent on a row it proposes or takes leases through. It isn't
    /// turned away for being an agent, and nothing but the proposals and
    /// the agent leases changed.
    MayPropose,
    /// The combination doesn't exist for this row, for the reason given.
    NotApplicable(&'static str),
}

/// The rows an agent's token may call to change something: it proposes,
/// withdraws its own proposal, and takes or gives up leases. Everything
/// else that changes the cluster refuses it.
const AGENT_MAY_CALL: &[(Method, &str)] = &[
    (Method::Post, "/v1/proposals"),
    (Method::Post, "/v1/proposals/{id}/withdraw"),
    (Method::Post, "/v1/leases"),
    (Method::Post, "/v1/leases/renew"),
    (Method::Post, "/v1/leases/release"),
];

/// The rows that answer a token scoped to another namespace with a 404,
/// not a 403: a proposal outside the caller's scope isn't there, so the
/// answer names nothing. The proposal they ask for exists, and the test
/// checks the row's own caller doesn't get a 404 for it.
const HIDDEN_FROM_OTHER_NAMESPACES: &[(Method, &str)] = &[
    (Method::Post, "/v1/proposals/{id}/approve"),
    (Method::Post, "/v1/proposals/{id}/reject"),
    (Method::Post, "/v1/proposals/{id}/withdraw"),
    (Method::Post, "/v1/proposals/{id}/undo"),
];

/// The expectation for `kind` calling `route`, from the matrix alone.
fn expectation(route: &Route, kind: CallerKind) -> Expectation {
    use CallerKind::*;
    use Expectation::*;
    let unauthorized = Refused(StatusCode::UNAUTHORIZED);
    let forbidden = Refused(StatusCode::FORBIDDEN);
    // The layer that checks a TLS client certificate against the
    // cluster's CAs wraps every route, public ones too.
    if kind == ForeignCluster {
        return forbidden;
    }
    if route.principal == RoutePrincipal::Public {
        return NotApplicable("a public row takes no token; see PUBLIC_ROWS");
    }
    let node_only = route.principal == RoutePrincipal::System;
    let changes = matches!(
        route.principal,
        RoutePrincipal::Deployer | RoutePrincipal::Admin
    );
    match kind {
        NoToken | Nonsense | NeverIssued | Expired | Revoked | RotatedOut
        | NodeCertificateAlone => unauthorized,
        NeighbourApp | NeighbourAppOnly
            if HIDDEN_FROM_OTHER_NAMESPACES.contains(&(route.method, route.path)) =>
        {
            Refused(StatusCode::NOT_FOUND)
        }
        NeighbourApp | NeighbourAppOnly if changes || node_only => forbidden,
        NeighbourApp | NeighbourAppOnly => match scoped_read(route) {
            Some(Scoped::Refuses) => forbidden,
            _ => Answers,
        },
        OtherNamespace if HIDDEN_FROM_OTHER_NAMESPACES.contains(&(route.method, route.path)) => {
            Refused(StatusCode::NOT_FOUND)
        }
        OtherNamespace if changes || node_only => forbidden,
        WorkloadScoped if changes || node_only => forbidden,
        OtherNamespace | WorkloadScoped => match scoped_read(route) {
            Some(Scoped::Refuses) => forbidden,
            _ => Answers,
        },
        TooLowRole if route.principal == RoutePrincipal::Admin => forbidden,
        TooLowRole => NotApplicable("no role sits between read-only and this row's"),
        ReadOnly if changes || node_only => forbidden,
        ReadOnly => Answers,
        Agent if AGENT_MAY_CALL.contains(&(route.method, route.path)) => MayPropose,
        Agent if changes || node_only => forbidden,
        Agent => NotApplicable("a row any token may read"),
        UserTokenOnNodeRoute if node_only => forbidden,
        UserTokenOnNodeRoute => NotApplicable("not a node's row"),
        ForeignCluster => unreachable!("answered above"),
    }
}

/// What a row any token may read does for a token scoped somewhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scoped {
    /// It refuses a scoped token outright, with a 403.
    Refuses,
    /// It answers with the caller's own things only. The unscoped reader's
    /// answer must succeed and carry [`MARKER`], and a scoped caller's must
    /// not: without the first half there was nothing to filter, and the
    /// row is [`Scoped::NotSeeded`].
    Filters,
    /// It answers everyone the same, because what it shows belongs to no
    /// tenant, for the reason given. The answer must not carry [`MARKER`]
    /// either.
    NotTenantData(&'static str),
    /// Nothing is known from this test: the harness seeds nothing the row
    /// would show, so the marker check is idle. The text is an issue's
    /// number where there is one, and otherwise why the harness can't
    /// seed the row.
    NotSeeded(&'static str),
}

/// Every row any token may read, with what a scoped token gets from it. A
/// row with no entry fails the test, and so does an entry for a row the
/// matrix doesn't have as `AnyToken`.
const SCOPED_READS: &[(Method, &str, Scoped)] = &[
    (Method::Get, "/", Scoped::Filters),
    (Method::Get, "/ui/app/{app}/{namespace}", Scoped::Refuses),
    (Method::Get, "/ui/node/{name}", Scoped::Filters),
    (Method::Get, "/ui/gitops", Scoped::Filters),
    (Method::Get, "/ui/fragment/apps", Scoped::Filters),
    (Method::Get, "/ui/fragment/batches", Scoped::Filters),
    (
        Method::Get,
        "/ui/fragment/nodes",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
    (Method::Get, "/ui/fragment/summary", Scoped::Filters),
    (Method::Get, "/ui/fragment/alerts", Scoped::Filters),
    (
        Method::Get,
        "/ui/fragment/app/{app}/{namespace}/instances",
        Scoped::Refuses,
    ),
    (
        Method::Get,
        "/ui/app/{app}/{namespace}/env",
        Scoped::Refuses,
    ),
    (Method::Get, "/ui/proposals", Scoped::Filters),
    (Method::Get, "/ui/proposal/{id}", Scoped::Filters),
    (Method::Get, "/v1/status", Scoped::Filters),
    (Method::Get, "/v1/apps", Scoped::Filters),
    (
        Method::Get,
        "/v1/apps/{app}/{namespace}/spec",
        Scoped::Refuses,
    ),
    (
        Method::Get,
        "/v1/readiness",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
    (Method::Get, "/v1/jobs", Scoped::Filters),
    (Method::Get, "/v1/jobs/definitions", Scoped::Filters),
    (Method::Get, "/v1/events", Scoped::Filters),
    (Method::Get, "/v1/ws/events", Scoped::Refuses),
    (
        Method::Get,
        "/v1/ws/logs/{app}/{namespace}",
        Scoped::Refuses,
    ),
    (Method::Get, "/v1/status/{app}/{namespace}", Scoped::Refuses),
    (Method::Get, "/v1/top", Scoped::Filters),
    (Method::Get, "/v1/logs/{app}/{namespace}", Scoped::Refuses),
    (
        Method::Get,
        "/v1/logs/entries/{app}/{namespace}",
        Scoped::Refuses,
    ),
    (
        Method::Get,
        "/v1/logs/query/{app}/{namespace}",
        Scoped::Refuses,
    ),
    (Method::Get, "/v1/capabilities", Scoped::NotSeeded("#3462")),
    (
        Method::Get,
        "/v1/capabilities/cluster",
        Scoped::NotSeeded("#3462"),
    ),
    (Method::Get, "/v1/diagnostics", Scoped::Filters),
    (Method::Get, "/v1/diagnostics/apps", Scoped::Filters),
    (Method::Get, "/v1/diagnostics/rollouts", Scoped::Filters),
    (Method::Post, "/v1/path", Scoped::Refuses),
    (
        Method::Get,
        "/v1/test/leases/{id}",
        Scoped::NotSeeded(
            "the seeded lease is the Deployer's, so the unscoped reader is refused too",
        ),
    ),
    (
        Method::Get,
        "/v1/cluster/nodes",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
    (Method::Get, "/v1/cluster/summary", Scoped::Filters),
    (Method::Get, "/v1/cluster/summary/node", Scoped::Refuses),
    (Method::Get, "/v1/cluster/summary/leader", Scoped::Refuses),
    (Method::Get, "/v1/cluster/capacity", Scoped::Refuses),
    (
        Method::Get,
        "/v1/nodes/{node}/relay/{*path}",
        Scoped::NotTenantData(RELAYS),
    ),
    (
        Method::Post,
        "/v1/nodes/{node}/relay/{*path}",
        Scoped::NotTenantData(RELAYS),
    ),
    (
        Method::Get,
        "/v1/cluster/council",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
    (
        Method::Get,
        "/v1/upgrade/status",
        Scoped::NotSeeded("#3462"),
    ),
    (
        Method::Get,
        "/v1/upgrade/cluster",
        Scoped::NotTenantData(UPGRADE_FACTS),
    ),
    (
        Method::Get,
        "/v1/os/boot-logs",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
    (
        Method::Get,
        "/v1/os/settings",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
    (Method::Get, "/v1/os/rollout", Scoped::NotSeeded("#3462")),
    (Method::Get, "/v1/acme", Scoped::Filters),
    (
        Method::Get,
        "/v1/addresses",
        Scoped::NotTenantData(ADDRESSES),
    ),
    (Method::Get, "/v1/resilience", Scoped::Refuses),
    (Method::Get, "/v1/moves", Scoped::Filters),
    (Method::Get, "/v1/rehearsals", Scoped::Filters),
    (Method::Get, "/v1/gitops", Scoped::Filters),
    (
        Method::Get,
        "/v1/policies",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
    (Method::Get, "/v1/policies/audit", Scoped::Filters),
    (Method::Get, "/v1/leases", Scoped::Filters),
    (Method::Get, "/v1/proposals", Scoped::Filters),
    (Method::Get, "/v1/proposals/{id}", Scoped::Filters),
    (Method::Get, "/v1/chaos/status", Scoped::NotSeeded("#3462")),
    (
        Method::Get,
        "/v1/snapshots/{namespace}/{app}",
        Scoped::Refuses,
    ),
    (Method::Get, "/v1/volumes", Scoped::Filters),
    (Method::Get, "/v1/fault", Scoped::Filters),
    (
        Method::Get,
        "/v1/fault/attempts",
        Scoped::NotSeeded(
            "an attempt is a job's task running, and this harness runs no task; \
             a_scoped_token_is_not_shown_another_tenants_running_attempts lists one",
        ),
    ),
    (Method::Get, "/v1/resolve", Scoped::Filters),
    (Method::Get, "/v1/resolve/{name}", Scoped::Filters),
    (Method::Get, "/v1/routes", Scoped::Filters),
    (Method::Get, "/v1/metrics", Scoped::Refuses),
    (Method::Get, "/v1/metrics/summary", Scoped::Refuses),
    (Method::Get, "/v1/metrics/keys", Scoped::Refuses),
    (Method::Get, "/v1/metrics/rollup", Scoped::Refuses),
    (Method::Get, "/v1/metrics/rollup/owned", Scoped::Refuses),
    (Method::Get, "/v1/metrics/rollup/reporters", Scoped::Refuses),
    (Method::Get, "/v1/metrics/cluster", Scoped::Refuses),
    (
        Method::Get,
        "/v1/metrics/app/{app}/{namespace}",
        Scoped::Refuses,
    ),
    (
        Method::Get,
        "/v1/metrics/app/{app}/{namespace}/chart",
        Scoped::Refuses,
    ),
    (Method::Get, "/v1/alerts", Scoped::Filters),
    (Method::Get, "/v1/logs/sql", Scoped::Refuses),
    (Method::Get, "/v1/deploys/active", Scoped::Filters),
    (Method::Get, "/v1/deploys/operations", Scoped::Filters),
    (Method::Get, "/v1/deploys/history/{app}", Scoped::Refuses),
    (Method::Get, "/v1/nodes/{node}/drain", Scoped::Refuses),
    (Method::Get, "/v1/images", Scoped::Filters),
    (Method::Get, "/v1/batch/{id}", Scoped::Refuses),
    (Method::Get, "/v1/batch/summaries", Scoped::Filters),
    (Method::Get, "/v1/batch/{id}/results", Scoped::Refuses),
    (
        Method::Get,
        "/v1/batch/{id}/tasks/{index}/logs",
        Scoped::Refuses,
    ),
    (Method::Get, "/v1/build/{id}", Scoped::Refuses),
    (
        Method::Get,
        "/v1/secret/public-key",
        Scoped::NotTenantData(CLUSTER_FACTS),
    ),
];

const CLUSTER_FACTS: &str = "the cluster's own facts, which belong to no tenant";
const ADDRESSES: &str =
    "a failover address is the cluster's: a name, a network and the node that holds it";

/// `ADDRESSES` holds only while every purpose an address can have is the
/// cluster's own. The match has no wildcard, so a purpose that serves a
/// workload (#662) doesn't compile until `GET /v1/addresses` is classified
/// again.
#[allow(dead_code)]
fn every_address_purpose_is_the_clusters(purpose: crate::address::AddressPurpose) {
    match purpose {
        crate::address::AddressPurpose::Ingress => {}
    }
}
const RELAYS: &str = "a relay: the node it forwards to answers, as the caller's own credential";
const UPGRADE_FACTS: &str = "the cluster upgrade's versions and nodes, which belong to no tenant";

/// The dashboard's decision forms. They act as an API token pasted into a
/// form that a browser session shows, so every caller with only a bearer
/// token, the row's own included, gets the same refusal page. What they
/// refuse is tested in `proposal_tests`, with a session.
const BROWSER_FORMS: &[(Method, &str)] = &[
    (Method::Post, "/ui/proposal/{id}/approve"),
    (Method::Post, "/ui/proposal/{id}/reject"),
    (Method::Post, "/ui/proposal/{id}/undo"),
];

fn scoped_read(route: &Route) -> Option<Scoped> {
    scoped_read_of(route.method, route.path)
}

fn scoped_read_of(wanted: Method, row: &str) -> Option<Scoped> {
    SCOPED_READS
        .iter()
        .find(|(method, path, _)| *method == wanted && *path == row)
        .map(|(_, _, scoped)| *scoped)
}

/// Whether `text` is an issue's number, as `#3461`.
fn is_issue(text: &str) -> bool {
    text.strip_prefix('#')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// `Filters` rows with a part the harness doesn't seed, and the issue that
/// covers the part. The row's filtering is shown for what is seeded only.
const PARTLY_SEEDED: &[(Method, &str, &str)] = &[];

/// The issue that covers every row of [`REFUSALS_NOT_SEARCHED`]: a scope
/// refusal's text names another tenant's object.
const REFUSALS_NOT_SEARCHED_ISSUE: &str = "#3463";

/// Rows whose refusal of a scoped caller isn't searched for [`MARKER`],
/// because the refusal names the object it hides
/// ([`REFUSALS_NOT_SEARCHED_ISSUE`]). An entry whose refusals all come back
/// without the marker fails the test.
const REFUSALS_NOT_SEARCHED: &[(Method, &str)] = &[
    (Method::Get, "/v1/batch/{id}"),
    (Method::Get, "/v1/batch/{id}/results"),
    (Method::Get, "/v1/batch/{id}/tasks/{index}/logs"),
    (Method::Get, "/v1/build/{id}"),
    (Method::Post, "/v1/batch/{id}/cancel"),
    (Method::Post, "/v1/jobs/runs/{id}/replay"),
    (Method::Post, "/v1/deploys/operations/{id}/cancel"),
    (Method::Delete, "/v1/fault/{id}"),
];

/// The rows whose answer to a caller who may read them is a stream that
/// doesn't end, so its body can't be read whole and searched. An entry for
/// a row whose answer does end fails the test.
const STREAMS: &[(Method, &str)] = &[];

/// Why a combination's status isn't asserted. The call is still made, and
/// the cluster is still compared before and after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ExceptionReason {
    /// The handler parses a node-to-node message before it asks who is
    /// calling, and the test doesn't build that message, so a wrong caller
    /// gets a 422 for the body. `authz::tests::
    /// every_system_route_requires_the_system_principal` reads the
    /// handler's source for the check instead.
    NodeMessageNotBuilt,
    /// A gap with an issue, whose number is the text.
    KnownGap(&'static str),
    /// The row refuses this caller because the object is somebody else's,
    /// and says so before anything about the caller's scope.
    RefusedByOwnership,
}

/// The council sections a known gap's call is known to write. A gap not
/// named here may change nothing.
fn known_gap_may_change(issue: &str) -> &'static [&'static str] {
    match issue {
        "#3465" => &["test_leases", "last_applied_log"],
        _ => &[],
    }
}

/// The combinations whose status can't be asserted, each with its reason.
/// `None` for the caller means every caller the row's handler would
/// otherwise refuse with a 403. An entry for a row the matrix no longer has, or one
/// that is never used, fails the test.
const EXCEPTIONS: &[(Method, &str, Option<CallerKind>, ExceptionReason)] = &[
    (
        Method::Delete,
        "/v1/test/leases/{id}",
        Some(CallerKind::NeighbourApp),
        ExceptionReason::RefusedByOwnership,
    ),
    (
        Method::Delete,
        "/v1/test/leases/{id}",
        Some(CallerKind::NeighbourAppOnly),
        ExceptionReason::RefusedByOwnership,
    ),
    (
        Method::Post,
        "/v1/test/leases/{id}/renew",
        Some(CallerKind::NeighbourApp),
        ExceptionReason::RefusedByOwnership,
    ),
    (
        Method::Post,
        "/v1/test/leases/{id}/renew",
        Some(CallerKind::NeighbourAppOnly),
        ExceptionReason::RefusedByOwnership,
    ),
    (
        Method::Post,
        "/v1/test/leases",
        Some(CallerKind::NeighbourAppOnly),
        ExceptionReason::KnownGap("#3465"),
    ),
    (
        Method::Post,
        "/v1/discovery/retire",
        None,
        ExceptionReason::NodeMessageNotBuilt,
    ),
    (
        Method::Post,
        "/v1/test/leases/{id}/renew",
        Some(CallerKind::OtherNamespace),
        ExceptionReason::RefusedByOwnership,
    ),
];

/// The ids of the objects [`Cluster::start`] makes, for the rows that name
/// one.
#[derive(Debug, Clone)]
struct Seeded {
    proposal: String,
    batch: String,
    test_lease: String,
    fault: String,
    build: String,
    /// A job run whose owner's outcome is unknown, and the digest of that
    /// owner's grants, which a replay has to name.
    run: String,
    replay_digest: String,
    /// A deployment waiting for its hook.
    operation: String,
}

impl Seeded {
    /// Ids nothing has, for a cluster that is still being seeded.
    fn nothing() -> Self {
        let none = || "7".to_string();
        Self {
            proposal: none(),
            batch: none(),
            test_lease: none(),
            fault: none(),
            build: none(),
            run: none(),
            replay_digest: "none".to_string(),
            operation: none(),
        }
    }
}

/// What a 401 from the auth middleware says. A refusal with anything else
/// in it came from somewhere other than the token check.
const TOKEN_REFUSALS: &[&str] = &[
    "missing authorization header",
    "invalid token",
    "token expired",
    "token rotated",
];

/// What a 403 from an access check says: a role, a scope, a `[permission]`
/// block, a node's identity or a certificate. A 403 with anything else in
/// it may be a later check answering, such as an object that isn't there,
/// and proves nothing about who may call the row.
const ACCESS_REFUSALS: &[&str] = &[
    "insufficient permissions",
    "an agent token can't",
    "internal endpoint: cluster node identity required",
    "token scope does not allow",
    "requires cluster-wide authority",
    "the internal service principal may not",
    "client certificate is no longer trusted",
    "does not grant",
];

/// One concrete request for a matrix row.
struct Call {
    method: reqwest::Method,
    path: String,
    body: String,
    content_type: Option<&'static str>,
    websocket: bool,
}

const JSON: Option<&'static str> = Some("application/json");

/// A workload fault on `api`, as `relish fault` sends it.
fn fault() -> serde_json::Value {
    serde_json::json!({
        "fault_type": {"type": "Pause"}, "target_service": "api", "namespace": NAMESPACE,
        "duration": {"secs": 1, "nanos": 0}, "injected_by": "", "acknowledged": true,
    })
}

/// The body for a row that takes one, and its content type: what the
/// row's own caller would send.
fn body_for(route: &Route) -> Option<(String, Option<&'static str>)> {
    use serde_json::json;
    if route.method == Method::Get {
        return None;
    }
    let current = json!(crate::compatibility::CURRENT);
    let array = json!({
        "name": "nightly", "namespace": NAMESPACE,
        "template": {"image": "report:latest", "command": ["true"]}, "spec": {"count": 1},
    });
    let lease = json!({"target": {"kind": "app", "namespace": NAMESPACE, "app": "api"}});
    let os = json!({"version": "2026.42.0", "channel_url": "https://example/os-channel.json"});
    let body = match route.path {
        // A manifest is TOML, with no content type.
        "/v1/apply" => return Some(("[app.fresh]\nimage = \"fresh:1\"\n".to_string(), None)),
        "/v1/jobs/runs" => json!({
            "name": "nightly", "namespace": NAMESPACE,
            "definition": {
                "template": {"image": "report:latest", "command": ["true"]},
                "cron": {"expression": "0 3 * * *"},
            },
        }),
        "/v1/scale/{app}/{namespace}" => json!({"replicas": 2}),
        "/v1/env/{app}/{namespace}" => json!({"set": {"KEY": "VALUE"}, "unset": []}),
        "/v1/exec/{app}/{namespace}" => json!({"command": ["true"]}),
        "/v1/snapshots/{namespace}/{app}/restore" => json!({"name": "nightly"}),
        "/v1/test/leases" | "/v1/test/leases/{id}/renew" => json!({"ttl_seconds": 60}),
        "/v1/upgrade/apply" => json!({
            "upgrade_id": "u1", "target_version": "0.9.0", "binary_sha256": "00",
            "embedded_signature": "", "external_signature": null,
            "source": {"LocalFile": {"path": "/nonexistent"}}, "network_provenance": false,
        }),
        "/v1/upgrade/start" => json!({"target_version": "v0.1.0", "binaries": {}}),
        "/v1/upgrade/cluster-rollback" => json!({"target_version": "v0.1.0", "nodes": []}),
        "/v1/os/stage" => json!({
            "rollout_id": "r", "version": "2026.42.0",
            "channel_url": "https://example/os-channel.json",
        }),
        "/v1/os/settings" => json!({"console_chaos": true}),
        "/v1/os/rollout/start" => os,
        "/v1/os/rollout/resume" => json!({"skip_drain": "w1"}),
        "/v1/addresses/move" => json!({"name": "front"}),
        "/v1/addresses/renew" => json!({"node_id": "node-1", "report": {}}),
        "/v1/addresses/release" => json!({
            "node_id": "node-1", "name": "front", "generation": 1,
            "reason": {"reason": "stopping"},
        }),
        "/v1/moves" => json!({"app": "web", "namespace": NAMESPACE, "to": "node-2"}),
        "/v1/moves/restore" => {
            json!({"app": "web", "namespace": NAMESPACE, "from": "file:///nonexistent",
                "archives": []})
        }
        "/v1/moves/report" => json!({"node": "node-1", "reports": []}),
        "/v1/moves/writer-leases/renew" => {
            json!({"node_id": "node-1", "replicas": [], "recovery_epoch": 0})
        }
        "/v1/rehearsals" => json!({
            "id": "r1", "app": "web", "namespace": NAMESPACE, "from": "file:///nonexistent",
            "archives": [], "validation": {"kind": "health"}, "allow_egress": false,
            "ttl_seconds": 60,
        }),
        "/v1/rehearsals/{id}/finish" => json!({
            "app": "web", "namespace": NAMESPACE, "outcome": {"status": "passed"}, "timings": {},
        }),
        "/v1/standby/report" => json!({
            "node": "node-1", "app": {"name": "db", "namespace": NAMESPACE}, "generation": 1,
            "cut": {
                "name": "g1-1", "sequence": 1, "taken_at_unix_ms": 1, "recorded_at_unix_ms": 0,
                "epoch": 0, "bytes": 0, "volume_ids": {},
            },
        }),
        "/v1/standby/cut" => {
            json!({"app": {"name": "db", "namespace": NAMESPACE}, "generation": 1})
        }
        "/v1/gitops/config" => json!({"config": null}),
        "/v1/cluster/export" | "/v1/secret/rotate" | "/v1/upgrade/rollback" => json!({}),
        "/v1/acme/settings" => json!({"settings": {}}),
        "/v1/leases" | "/v1/leases/renew" | "/v1/leases/release" | "/v1/leases/break" => lease,
        // The agent's own proposal is for `api`; a person's, seeded at the
        // start, is pending on `web`.
        "/v1/proposals" => json!({
            "kind": "scale", "namespace": NAMESPACE, "app": "api", "replicas": 4,
            "reason": "promise 9",
        }),
        "/v1/proposals/{id}/reject" => json!({"reason": "promise 9"}),
        "/v1/chaos/reserve" => json!({"boot_id": "boot", "request": fault()}),
        "/v1/chaos/fence" => json!({
            "reservation": {
                "sequence": 1, "boot_id": "boot", "request": fault(), "cleanup_after_unix_ms": 0,
            },
            "only_if_finished": true,
        }),
        "/v1/volumes/failover" => json!({"app": "web", "namespace": NAMESPACE, "yes": true}),
        "/v1/fault" if route.method == Method::Post => fault(),
        "/v1/discovery/withdrawn" => json!({"compatibility": current, "generation": 1}),
        "/v1/logs/export" => json!({"destination": "/nonexistent/reliaburger-export"}),
        "/v1/rollouts/failed" => json!({
            "app_name": "web", "namespace": NAMESPACE, "node": "node-1", "fingerprint": "0",
            "reason": "test",
        }),
        "/v1/test/leases/retired" => json!({
            "lease_id": "lease", "placement": {
                "app_id": {"name": "web", "namespace": NAMESPACE}, "node_id": "node-1",
            },
        }),
        "/v1/nodes/decommission" => {
            json!({"node_id": "worker-9", "workloads_stopped": true, "reason": "test"})
        }
        "/v1/nodes/{node}/drain" => json!({"timeout_secs": 60}),
        "/v1/batch" => json!({"jobs": [{
            "name": "render", "namespace": NAMESPACE,
            "spec": {"image": "x:1", "command": ["true"]},
        }]}),
        "/v1/batch/array" => array,
        "/v1/batch/manifest" => json!({
            "name": "nightly", "namespace": NAMESPACE,
            "cohort": [{
                "name": "small", "count": 1,
                "template": {"image": "report:latest", "command": ["true"]},
            }],
        }),
        "/v1/batch/array/sync" => {
            json!({"version": {"epoch": 0, "term": 0, "index": 0}, "known": [], "arrays": []})
        }
        "/v1/build" | "/v1/build/run" => json!({
            "name": "api-image",
            "context_digest": format!("sha256:{}", "0".repeat(64)),
            "spec": {"context": ".", "destination": "pickle://default/api:v1"},
        }),
        "/v1/build/track" => {
            json!({"op": "update", "build_id": 1, "state": {"status": "running"}})
        }
        "/v1/build/sign" => json!({"build_id": 1, "namespace": NAMESPACE, "digests": []}),
        "/v1/identity/sign" => json!({"digest": "sha256:00", "public_key": "", "signature": ""}),
        "/v1/token/create" => json!({"name": "p9-made", "role": "deployer"}),
        "/v1/token/revoke" => json!({"name": "p9-spare-revoke"}),
        "/v1/token/rotate" => json!({"name": "p9-spare-rotate"}),
        "/v1/join-token/create" => json!({"ttl_seconds": 900, "node_id": "node-02"}),
        "/v1/join-token/revoke" => json!({"node_id": "node-7"}),
        "/v1/perimeter/admit" => json!({"address": "203.0.113.9", "minutes": 5}),
        "/v1/ca/rotation/prepare" | "/v1/ca/rotation/finalize" => json!({"role": "Node"}),
        "/v1/ca/rotation/begin" => json!({"role": "Node", "certificate_b64": ""}),
        "/v1/path" => json!({
            "source": "api", "source_namespace": NAMESPACE,
            "destination": "web", "destination_namespace": NAMESPACE, "port": null,
        }),
        "/v1/cluster/renew" => json!({"compatibility": current, "csr_b64": ""}),
        "/v1/cluster/trust-ack" => {
            json!({"compatibility": current, "node_ca_fingerprints": []})
        }
        "/v1/cluster/workload-csr" => json!({
            "compatibility": current, "instance_id": "default__api-0", "workload_type": "App",
            "csr_der": "",
        }),
        "/v1/registry/propose" => json!({
            "compatibility": current,
            "mutation": {"WriterRetired": {
                "lease_id": "lease", "repository": "default/api", "node_id": 1,
            }},
        }),
        "/v1/registry/query" => {
            json!({"compatibility": current, "node_id": 1, "query": "Images"})
        }
        _ => return None,
    };
    Some((body.to_string(), JSON))
}

/// The request for `route`: every path parameter filled in, a query
/// where the row needs one, and the body its own caller would send.
fn call_for(route: &Route, seeded: &Seeded) -> Call {
    let id = if route.path == "/v1/fault/{id}" {
        seeded.fault.as_str()
    } else if route.path == "/v1/jobs/runs/{id}/replay" {
        seeded.run.as_str()
    } else if route.path == "/v1/deploys/operations/{id}/cancel" {
        seeded.operation.as_str()
    } else if route.path == "/v1/build/{id}" {
        seeded.build.as_str()
    } else if route.path.contains("/proposal") {
        seeded.proposal.as_str()
    } else if route.path.starts_with("/v1/test/leases/") {
        seeded.test_lease.as_str()
    } else if route.path.starts_with("/v1/batch/") {
        seeded.batch.as_str()
    } else {
        "7"
    };
    // Stopping or deleting `api` would leave the rows after it nothing to
    // act on, so those two take the spare app.
    let app = match route.path {
        "/v1/stop/{app}/{namespace}" | "/v1/delete/{app}/{namespace}" => "spare",
        _ => "api",
    };
    let path = route
        .path
        .replace("{app}", app)
        .replace("{namespace}", NAMESPACE)
        .replace(
            "{name}",
            match route.path {
                "/ui/node/{name}" => "node-1",
                "/v1/resolve/{name}" => "api",
                _ => "nightly",
            },
        )
        .replace("{node_id}", "node-1")
        .replace("{node}", "node-x")
        .replace("{index}", "0")
        .replace("{id}", id)
        .replace("{*path}", "v1/status");
    let query = match (route.method, route.path) {
        (_, "/v1/logs/sql") => "?q=SELECT%20*%20FROM%20logs",
        (_, "/v1/metrics/app/{app}/{namespace}/chart") => "?name=process_cpu_percent&kind=gauge",
        (_, "/v1/port-forward/{app}/{namespace}" | "/v1/ws/port-forward/{app}/{namespace}") => {
            "?port=8080"
        }
        (_, "/v1/moves/{id}/volumes/chunk") => "?volume=data&path=data.tar",
        (_, "/v1/standby/stream") => "?namespace=default&app=db&cut=g1-1&volume=data",
        (Method::Delete, "/v1/volumes/{namespace}/{app}") => "?path=/data",
        (Method::Delete, "/v1/fault") => "?service=api&namespace=default",
        _ => "",
    };
    let (body, content_type) = match route.path {
        // A replay names the grants it accepts running again.
        "/v1/jobs/runs/{id}/replay" => (
            serde_json::json!({
                "acknowledged": true, "node": "node-1", "grant_digest": seeded.replay_digest,
            })
            .to_string(),
            JSON,
        ),
        _ => body_for(route).unwrap_or_default(),
    };
    Call {
        method: match route.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Delete => reqwest::Method::DELETE,
        },
        path: format!("{path}{query}"),
        body,
        content_type,
        websocket: route.path.starts_with("/v1/ws/"),
    }
}

/// What a caller presents: a bearer token, a TLS client certificate, both
/// or neither.
#[derive(Debug, Clone, Default)]
struct Credential {
    bearer: Option<String>,
    peer: Option<&'static str>,
}

impl Credential {
    fn bearer(token: &str) -> Self {
        Self {
            bearer: Some(token.to_string()),
            peer: None,
        }
    }
}

/// In a list of what may change: the count of acting agent commands.
const AGENT_COMMANDS: &str = "agent commands";

/// Everything the test compares before and after a call.
#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    /// The council's whole replicated state, serialised: apps, placements
    /// (`scheduling`), tokens, permissions, policies, cordons, drains,
    /// moves, proposals, leases and the rest, with the id of the last Raft
    /// entry applied, so any committed write shows.
    council: serde_json::Value,
    /// The token list the auth layer checks bearers against.
    tokens: Vec<ApiToken>,
    /// The node agent's instance records, as `GET /v1/status` reads them.
    instances: serde_json::Value,
    /// How many commands that act, not just read, the API has sent the
    /// node's agent ([`only_reads`]).
    agent_commands: u64,
}

impl Snapshot {
    /// What differs from `before`, by name. `allowed` lists the council
    /// sections that may differ.
    fn changes_since(&self, before: &Snapshot, allowed: &[&str]) -> Vec<String> {
        let mut changed = Vec::new();
        let empty = serde_json::Map::new();
        let now = self.council.as_object().unwrap_or(&empty);
        let then = before.council.as_object().unwrap_or(&empty);
        for key in now.keys().chain(then.keys()) {
            if now.get(key) != then.get(key)
                && !allowed.contains(&key.as_str())
                && !changed.contains(&format!("council.{key}"))
            {
                changed.push(format!("council.{key}"));
            }
        }
        if self.tokens != before.tokens {
            changed.push("the auth layer's tokens".to_string());
        }
        if self.instances != before.instances {
            changed.push("the agent's instances".to_string());
        }
        if self.agent_commands != before.agent_commands && !allowed.contains(&AGENT_COMMANDS) {
            changed.push(format!(
                "{} acting commands reached the agent",
                self.agent_commands - before.agent_commands
            ));
        }
        changed
    }
}

/// A one-node cluster behind the real router: a real council, the real
/// auth middleware over real tokens, and a real node agent on a mock
/// container runtime.
struct Cluster {
    address: std::net::SocketAddr,
    council: Arc<crate::council::CouncilNode>,
    /// The council's other voters, when it has any.
    followers: Vec<Arc<crate::council::CouncilNode>>,
    tokens: crate::sesame::auth::TokenStore,
    /// Straight to the agent, for reading its instances without counting.
    agent: mpsc::Sender<AgentCommand>,
    agent_commands: Arc<AtomicU64>,
    client: reqwest::Client,
    stop: CancellationToken,
    credentials: BTreeMap<CallerKind, Credential>,
    admin: String,
    deployer: String,
    reader: String,
    /// The cluster's own service token with its own node certificate: a
    /// node.
    node: Credential,
    seeded: Seeded,
    /// This node's record of what it deployed, which a rollback reads.
    history: Arc<RwLock<crate::bun::agent::DeployHistory>>,
    /// This cluster's node certificate and another cluster's, as the
    /// connection layer would hand them on.
    certificates: (Vec<u8>, Vec<u8>),
    /// The router `address` serves, for a second listener.
    router: Router,
    _logs: tempfile::TempDir,
    _metrics: tempfile::TempDir,
    _volumes: tempfile::TempDir,
}

/// The connection layer's part: the certificate the client showed in the
/// TLS handshake, as a request extension. The client names it in
/// [`PEER_HEADER`].
fn with_peer_certificates(app: Router, home: &[u8], foreign: &[u8]) -> Router {
    let (home, foreign) = (home.to_vec(), foreign.to_vec());
    app.layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let certificate = match request
                .headers()
                .get(PEER_HEADER)
                .and_then(|value| value.to_str().ok())
            {
                Some(HOME_PEER) => Some(home.clone()),
                Some(FOREIGN_PEER) => Some(foreign.clone()),
                _ => None,
            };
            if let Some(certificate) = certificate {
                request
                    .extensions_mut()
                    .insert(TlsPeerCertificate(certificate.into()));
            }
            next.run(request)
        },
    ))
}

/// Serve `app` on a port of its own until `stop` is cancelled.
async fn serve(app: Router, stop: &CancellationToken) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let serving = stop.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { serving.cancelled().await })
            .await
            .unwrap();
    });
    address
}

/// A real agent on the mock runtime behind a counter: every command sent
/// to the second sender is counted on the way, unless it only reads. The
/// first sender goes straight to the agent.
fn counted_agent(
    stop: &CancellationToken,
    volumes: &std::path::Path,
) -> (
    mpsc::Sender<AgentCommand>,
    mpsc::Sender<AgentCommand>,
    Arc<AtomicU64>,
) {
    let (agent_tx, agent_rx) = mpsc::channel(64);
    let mut bun = BunAgent::new(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        agent_rx,
        stop.clone(),
    );
    bun.set_volumes_dir(volumes.to_path_buf());
    tokio::spawn(async move { bun.run().await });
    let agent_commands = Arc::new(AtomicU64::new(0));
    let (counted_tx, mut counted_rx) = mpsc::channel::<AgentCommand>(64);
    let (forward, counter, stopping) = (agent_tx.clone(), agent_commands.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            let command = tokio::select! {
                () = stopping.cancelled() => return,
                command = counted_rx.recv() => match command {
                    Some(command) => command,
                    None => return,
                },
            };
            if !only_reads(&command) {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            if forward.send(command).await.is_err() {
                return;
            }
        }
    });
    (agent_tx, counted_tx, agent_commands)
}

/// Whether an agent command only reads. Anything not listed counts as
/// acting, so a new command is treated as a change until someone says
/// otherwise.
fn only_reads(command: &AgentCommand) -> bool {
    matches!(
        command,
        AgentCommand::Status { .. }
            | AgentCommand::ListFaults { .. }
            | AgentCommand::DeployOperations { .. }
            | AgentCommand::Resolve { .. }
            | AgentCommand::ResolveAll { .. }
            | AgentCommand::Routes { .. }
            | AgentCommand::DesiredApps { .. }
            | AgentCommand::CurrentResources { .. }
            | AgentCommand::ActiveImages { .. }
            | AgentCommand::Logs { .. }
            | AgentCommand::FollowLogs { .. }
            | AgentCommand::ResolveExecutionLogs { .. }
            | AgentCommand::LogCaptures { .. }
            | AgentCommand::Nodes { .. }
            | AgentCommand::Council { .. }
            | AgentCommand::SnapshotList { .. }
            | AgentCommand::VolumeInventory { .. }
            | AgentCommand::VolumesDir { .. }
            | AgentCommand::UpgradeStatus { .. }
            | AgentCommand::AppConfig { .. }
    )
}

/// The test policy of a development cluster that lets a person take test
/// leases and inject workload faults, so those rows answer their own
/// caller.
fn capabilities() -> crate::bun::capabilities::StaticCapabilities {
    use crate::testkit::safety::{ClusterSafetyClass, ClusterTestPolicy, OperationPermission};
    crate::bun::capabilities::StaticCapabilities {
        test_policy: ClusterTestPolicy {
            safety_class: ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                OperationPermission::ProvisionIsolatedWorkloads,
                OperationPermission::InjectWorkloadFaults,
            ]),
            max_lease_seconds: 60,
            ..ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    }
}

fn scoped(namespace: &str) -> TokenScope {
    TokenScope {
        apps: None,
        namespaces: Some(vec![namespace.to_string()]),
    }
}

impl Cluster {
    async fn start(tag: &str) -> Self {
        Self::start_with(tag, capabilities(), false).await
    }

    /// [`Cluster::start`] with another test policy, and, with `members`,
    /// a gossip membership of the one node, which a node fault's safety
    /// check asks for.
    async fn start_with(
        tag: &str,
        policy: crate::bun::capabilities::StaticCapabilities,
        members: bool,
    ) -> Self {
        Self::start_on(tag, policy, members, 1).await
    }

    /// [`Cluster::start`] on a council of three voters, so a follower with
    /// a seat can be asked too ([`SecondNode::follower`]).
    async fn start_with_followers(tag: &str) -> Self {
        Self::start_on(tag, capabilities(), false, 3).await
    }

    async fn start_on(
        tag: &str,
        policy: crate::bun::capabilities::StaticCapabilities,
        members: bool,
        voters: u64,
    ) -> Self {
        let seed_tests = !members && {
            use crate::testkit::safety::OperationPermission;
            let allowed = &policy.test_policy.allowed_operations;
            allowed.contains(&OperationPermission::ProvisionIsolatedWorkloads)
                && allowed.contains(&OperationPermission::InjectWorkloadFaults)
        };
        let membership = members.then(|| {
            Arc::new(RwLock::new(vec![NodeMembershipInfo {
                node_id: crate::meat::NodeId::new("node-1"),
                address: std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
                api_advertised: true,
                jobs: None,
            }]))
        });
        let (council, init, followers) = if voters == 1 {
            let (council, _log, init) = super::tests::seeded_council_with_init(tag).await;
            (council, init, Vec::new())
        } else {
            // Led by node 1, and seeded as the one-voter council is.
            let mut nodes = super::tests::council_of(voters).await;
            let init = crate::sesame::init::initialize_cluster("apitest", "node-1").unwrap();
            let seeded = nodes[0]
                .write(crate::council::RaftRequest::SecurityStateInit(Box::new(
                    init.security_state.clone(),
                )))
                .await;
            assert!(seeded.is_ok(), "seeding the security state: {seeded:?}");
            let leader = nodes.remove(0);
            (leader, init, nodes)
        };
        let foreign = crate::sesame::init::initialize_cluster("elsewhere", "node-1").unwrap();
        let service_token =
            crate::sesame::token::derive_service_token(&init.master_secret).unwrap();
        let foreign_service_token =
            crate::sesame::token::derive_service_token(&foreign.master_secret).unwrap();

        let own: crate::config::app::AppSpec =
            toml::from_str("image = \"own:1\"\nreplicas = 1").unwrap();
        council
            .write(crate::council::RaftRequest::AppSpec {
                app_id: crate::meat::AppId::new(OWN_APP, NAMESPACE),
                spec: Box::new(own),
            })
            .await
            .unwrap();
        for app in ["api", "web", "spare", MARKER_APP] {
            // Nine replicas of the marker app, for the policy below.
            let replicas = if app == MARKER_APP { 9 } else { 1 };
            // The marker app asks for an ACME certificate, which makes its
            // host one `GET /v1/acme` lists.
            let ingress = if app == MARKER_APP {
                format!("port = 8080\n[ingress]\nhost = \"{MARKER_ACME_HOST}\"\ntls = \"acme\"\n")
            } else {
                String::new()
            };
            let spec: crate::config::app::AppSpec = toml::from_str(&format!(
                "image = \"{MARKER}-image-{app}:1\"\nreplicas = {replicas}\n\
                 env = {{ P9 = \"{MARKER}-env\" }}\n{ingress}"
            ))
            .unwrap();
            council
                .write(crate::council::RaftRequest::AppSpec {
                    app_id: crate::meat::AppId::new(app, NAMESPACE),
                    spec: Box::new(spec),
                })
                .await
                .unwrap();
        }

        // The tokens, in the council and in the auth layer's list, as a
        // node's refresh leaves them.
        let mint = |name: &str, role: ApiRole, scope: TokenScope| {
            create_token(name, role, scope, None).unwrap()
        };
        let admin = mint("p9-admin", ApiRole::Admin, TokenScope::default());
        let deployer = mint("p9-deployer", ApiRole::Deployer, TokenScope::default());
        let reader = mint("p9-reader", ApiRole::ReadOnly, TokenScope::default());
        let elsewhere = mint("p9-elsewhere", ApiRole::Admin, scoped(OTHER_NAMESPACE));
        let workload = mint(
            "p9-workload",
            ApiRole::ReadOnly,
            TokenScope {
                apps: Some(vec!["tenant".to_string()]),
                namespaces: Some(vec![OTHER_NAMESPACE.to_string()]),
            },
        );
        let neighbour = mint(
            "p9-neighbour",
            ApiRole::Deployer,
            TokenScope {
                apps: Some(vec![OWN_APP.to_string()]),
                namespaces: Some(vec![NAMESPACE.to_string()]),
            },
        );
        let neighbour_app_only = mint(
            "p9-neighbour-app-only",
            ApiRole::Deployer,
            TokenScope {
                apps: Some(vec![OWN_APP.to_string()]),
                namespaces: None,
            },
        );
        let mut agent = mint("p9-agent", ApiRole::Deployer, TokenScope::default());
        agent.token.kind = TokenKind::Agent;
        let mut expired = mint("p9-expired", ApiRole::Admin, TokenScope::default());
        expired.token.expires_at = Some(SystemTime::now() - Duration::from_secs(3_600));
        let revoked = mint("p9-revoked", ApiRole::Admin, TokenScope::default());
        let author = mint("p9-author", ApiRole::Deployer, TokenScope::default());
        // For the row's own caller to revoke and rotate.
        let spare_revoke = mint("p9-spare-revoke", ApiRole::ReadOnly, TokenScope::default());
        let spare_rotate = mint("p9-spare-rotate", ApiRole::ReadOnly, TokenScope::default());
        // A rotation whose grace period ended a second ago.
        let old = mint("p9-rotated", ApiRole::Admin, TokenScope::default());
        let mut rotated = old.token.clone();
        let rotation = crate::sesame::token::rotate_token(
            &old.token,
            SystemTime::now(),
            Duration::from_secs(60),
        )
        .unwrap();
        crate::sesame::token::apply_rotation(&mut rotated, &rotation.rotation);
        rotated
            .previous_secret
            .as_mut()
            .expect("a rotation with a grace period keeps the old secret")
            .valid_until = SystemTime::now() - Duration::from_secs(1);

        let stored = vec![
            admin.token.clone(),
            deployer.token.clone(),
            reader.token.clone(),
            elsewhere.token.clone(),
            workload.token.clone(),
            neighbour.token.clone(),
            neighbour_app_only.token.clone(),
            agent.token.clone(),
            expired.token.clone(),
            revoked.token.clone(),
            author.token.clone(),
            spare_revoke.token,
            spare_rotate.token,
            rotated,
        ];
        for token in &stored {
            council
                .write(crate::council::RaftRequest::CreateApiToken(token.clone()))
                .await
                .unwrap();
        }
        let tokens = crate::sesame::auth::new_token_store();
        *tokens.write().await = stored;

        // A volume of the marker app's, as the node's runtime would have
        // provisioned it: a directory and its record, which is all
        // `GET /v1/volumes` reads.
        let volumes = tempfile::tempdir().unwrap();
        crate::grill::volume::VolumeManager::new(volumes.path())
            .create_managed_volume(NAMESPACE, MARKER_APP, std::path::Path::new("/data"), None)
            .expect("a plain volume");
        let stop = CancellationToken::new();
        let (agent_tx, counted_tx, agent_commands) = counted_agent(&stop, volumes.path());
        let config = crate::config::Config::parse(&format!(
            "[app.api]\nimage = \"{MARKER}-image-api:1\"\n\n\
             [app.web]\nimage = \"{MARKER}-image-web:1\"\n\n\
             [app.spare]\nimage = \"{MARKER}-image-spare:1\"\n\n\
             [app.{OWN_APP}]\nimage = \"own:1\"\n\n\
             [app.{MARKER_APP}]\nimage = \"{MARKER}-image:1\"\n\
             env = {{ P9 = \"{MARKER}-env\" }}\n"
        ))
        .unwrap();
        let (events, mut progress) = mpsc::channel(64);
        agent_tx
            .send(AgentCommand::Deploy { config, events })
            .await
            .unwrap();
        while progress.recv().await.is_some() {}
        // What the leader tells every node about the rest of the cluster:
        // `api` serves a port from another node, behind an ingress host.
        let catalog = crate::onion::catalog::EndpointCatalog::rebuild([(
            crate::onion::service_id::ServiceId::new(NAMESPACE, "api"),
            8080,
            vec![crate::onion::catalog::CatalogBackend {
                execution: None,
                node_id: MARKER_NODE.to_string(),
                node_ip: "192.0.2.7".parse().unwrap(),
                host_port: 30001,
                healthy: true,
            }],
        )])
        .unwrap();
        let ingress: crate::config::app::IngressSpec =
            toml::from_str(&format!("host = \"{MARKER_HOST}\"\ntls = \"disabled\"")).unwrap();
        let (response, published) = oneshot::channel();
        agent_tx
            .send(AgentCommand::SyncClusterCatalog {
                generation: 1,
                catalog: Box::new(catalog),
                ingress: vec![crate::cluster::orchestrate::IngressAssignment {
                    name: "api".to_string(),
                    namespace: NAMESPACE.to_string(),
                    config: ingress,
                }],
                response,
            })
            .await
            .unwrap();
        published
            .await
            .unwrap()
            .expect("the agent takes the catalogue");
        // An alert firing on the marker app's own series. A rule fires on
        // the second reading past its threshold.
        let mut alerts =
            crate::mayo::alert::AlertEvaluator::new(vec![crate::mayo::alert::AlertRule {
                name: "p9_seeded_alert".to_string(),
                metric_name: "p9_seeded_metric".to_string(),
                threshold: 1.0,
                operator: crate::mayo::alert::AlertOperator::GreaterThan,
                for_duration: Duration::ZERO,
                severity: crate::mayo::alert::AlertSeverity::Warning,
                description: "seeded for promise 9".to_string(),
            }]);
        let reading = std::collections::HashMap::from([(
            crate::mayo::types::MetricKey {
                name: crate::mayo::types::MetricName::new("p9_seeded_metric"),
                labels: BTreeMap::from([("app".to_string(), format!("{NAMESPACE}/{MARKER_APP}"))]),
            },
            2.0,
        )]);
        alerts.evaluate(&reading);
        alerts.evaluate(&reading);
        assert_eq!(alerts.firing_alerts().len(), 1, "the seeded alert fires");

        // The marker app's instance was throttled over the last minute,
        // which `GET /v1/diagnostics` reads from the node's metrics store.
        let metrics = tempfile::tempdir().unwrap();
        let mut mayo = crate::mayo::store::MayoStore::new(metrics.path().to_path_buf());
        let now = crate::mayo::types::Sample::now(0.0).timestamp;
        for (name, at, value) in [
            ("process_cpu_periods_total", now - 70, 1000.0),
            ("process_cpu_periods_total", now - 10, 1600.0),
            ("process_cpu_throttled_periods_total", now - 70, 100.0),
            ("process_cpu_throttled_periods_total", now - 10, 700.0),
        ] {
            let labels = BTreeMap::from([
                ("app".to_string(), format!("{NAMESPACE}/{MARKER_APP}")),
                (
                    "instance".to_string(),
                    format!("{NAMESPACE}__{MARKER_APP}-0"),
                ),
                ("namespace".to_string(), NAMESPACE.to_string()),
            ]);
            mayo.insert(
                &crate::mayo::types::MetricKey::with_labels(name, labels),
                crate::mayo::types::Sample::at(at, value),
            );
        }
        mayo.flush().await.unwrap();

        let logs = tempfile::tempdir().unwrap();
        let log_store = crate::ketchup::log_store::LogStore::new(logs.path().to_path_buf());
        let history = Arc::new(RwLock::new(crate::bun::agent::DeployHistory::default()));
        let app = router_with_upgrade(
            counted_tx,
            Some(Arc::new(RwLock::new(mayo))),
            Some(Arc::new(RwLock::new(log_store))),
            Some(Arc::clone(&history)),
            None,
            Some(Arc::new(RwLock::new(alerts))),
            Some(Arc::clone(&council)),
            Some(Arc::clone(&tokens)),
            Some(service_token.clone()),
            None,
            membership,
            None,
            None,
            9117,
            Some(Arc::new(RwLock::new(crate::bun::events::EventStore::new()))),
            None,
            None,
            "default".to_string(),
            Some("node-1".to_string()),
            crate::bun::build_runner::BuildSettings::with_timeout(900),
            crate::cluster::ClusterHttp::plaintext(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            policy,
            crate::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
            None,
        );
        let home_certificate = init.node_certificate.certificate_der.clone();
        let foreign_certificate = foreign.node_certificate.certificate_der.clone();
        let app = with_peer_certificates(app, &home_certificate, &foreign_certificate);
        let address = serve(app.clone(), &stop).await;

        let never_issued = mint("p9-never-issued", ApiRole::Admin, TokenScope::default());
        let credentials = BTreeMap::from([
            (CallerKind::NoToken, Credential::default()),
            (CallerKind::Nonsense, Credential::bearer("open-sesame")),
            (
                CallerKind::NeverIssued,
                Credential::bearer(&never_issued.plaintext),
            ),
            (CallerKind::Expired, Credential::bearer(&expired.plaintext)),
            (CallerKind::Revoked, Credential::bearer(&revoked.plaintext)),
            (CallerKind::RotatedOut, Credential::bearer(&old.plaintext)),
            (
                CallerKind::OtherNamespace,
                Credential::bearer(&elsewhere.plaintext),
            ),
            (
                CallerKind::WorkloadScoped,
                Credential::bearer(&workload.plaintext),
            ),
            (
                CallerKind::NeighbourApp,
                Credential::bearer(&neighbour.plaintext),
            ),
            (
                CallerKind::NeighbourAppOnly,
                Credential::bearer(&neighbour_app_only.plaintext),
            ),
            (
                CallerKind::TooLowRole,
                Credential::bearer(&deployer.plaintext),
            ),
            (CallerKind::ReadOnly, Credential::bearer(&reader.plaintext)),
            (CallerKind::Agent, Credential::bearer(&agent.plaintext)),
            (
                CallerKind::NodeCertificateAlone,
                Credential {
                    bearer: None,
                    peer: Some(HOME_PEER),
                },
            ),
            (
                CallerKind::UserTokenOnNodeRoute,
                Credential::bearer(&admin.plaintext),
            ),
            (
                CallerKind::ForeignCluster,
                Credential {
                    bearer: Some(foreign_service_token),
                    peer: Some(FOREIGN_PEER),
                },
            ),
        ]);
        let mut cluster = Self {
            seeded: Seeded::nothing(),
            history,
            _logs: logs,
            _metrics: metrics,
            _volumes: volumes,
            certificates: (home_certificate, foreign_certificate),
            router: app,
            address,
            council,
            followers,
            tokens,
            agent: agent_tx,
            agent_commands,
            client: reqwest::Client::new(),
            stop,
            credentials,
            admin: admin.plaintext,
            deployer: deployer.plaintext,
            reader: reader.plaintext,
            node: Credential {
                bearer: Some(service_token),
                peer: Some(HOME_PEER),
            },
        };

        // Revoke through the API, as an operator would.
        let (status, body) = cluster
            .send(
                &Call {
                    method: reqwest::Method::POST,
                    path: "/v1/token/revoke".to_string(),
                    body: r#"{"name":"p9-revoked"}"#.to_string(),
                    content_type: Some("application/json"),
                    websocket: false,
                },
                &Credential::bearer(&cluster.admin),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "revoking a token: {body}");

        // The objects the rows that take an id act on: a person's pending
        // proposal, a task array and a test lease.
        let author = Credential::bearer(&author.plaintext);
        let deployer = Credential::bearer(&cluster.deployer);
        cluster.seeded = Seeded {
            proposal: cluster
                .seed(
                    "/v1/proposals",
                    &author,
                    serde_json::json!({
                        "kind": "scale", "namespace": NAMESPACE, "app": "web", "replicas": 3,
                        "reason": "p9-default-marker-reason",
                    }),
                    "id",
                )
                .await,
            batch: cluster
                .seed(
                    "/v1/batch/array",
                    &deployer,
                    serde_json::json!({
                        "name": "p9-default-marker-batch", "namespace": NAMESPACE,
                        "template": {"image": "report:latest", "command": ["true"]},
                        "spec": {"count": 1},
                    }),
                    "batch_id",
                )
                .await,
            ..Seeded::nothing()
        };
        cluster.seed_deployment().await;
        cluster.seed_image_and_address().await;
        cluster.seed_move_and_gitops().await;
        // A policy the marker app breaks, so the policy audit has a tenant's
        // app to list, and a build that pushes to the marker app.
        for (name, spec) in crate::config::Config::parse(
            "[policy.p9-nine-is-too-many]\ndeny = 'app.replicas > 8'\nmessage = 'p9'\n",
        )
        .unwrap()
        .policy
        {
            cluster
                .council
                .write(crate::council::RaftRequest::PolicySpec {
                    name,
                    spec: Box::new(spec),
                })
                .await
                .unwrap();
        }
        let registered = cluster
            .council
            .write(crate::council::RaftRequest::BuildRegister {
                build: crate::bun::build_runner::BuildRecord {
                    name: "p9-default-marker-build".to_string(),
                    runner_node: Some("elsewhere".to_string()),
                    state: crate::bun::build_runner::BuildState::Failed {
                        reason: "p9-default-marker-build-output".to_string(),
                    },
                    created_at_epoch_secs: 1,
                    repository: Some(format!("{NAMESPACE}/{MARKER_APP}")),
                },
            })
            .await
            .unwrap();
        if let crate::council::types::CouncilResponse::BuildRegistered { build_id } = registered {
            cluster.seeded.build = build_id.to_string();
        }
        // An agent lease on the marker app.
        let (status, body) = cluster
            .post(
                "/v1/leases",
                &cluster.deployer,
                serde_json::json!({
                    "target": {"kind": "app", "namespace": NAMESPACE, "app": MARKER_APP},
                    "purpose": "p9-default-marker-lease",
                }),
            )
            .await;
        assert!(status.is_success(), "seeding a lease: {status} {body}");
        // A cluster whose policy has the test operations off, or one with
        // a membership whose members advertise no policy, can't seed these.
        if !seed_tests {
            return cluster;
        }
        cluster.seeded.test_lease = cluster
            .seed(
                "/v1/test/leases",
                &deployer,
                serde_json::json!({"ttl_seconds": 60}),
                "lease_id",
            )
            .await;
        // A real workload fault on the marker app, for the rows that clear
        // one by id.
        let (status, body) = cluster
            .post(
                "/v1/fault",
                &cluster.deployer,
                serde_json::json!({
                    "fault_type": {"type": "DnsNxdomain"}, "target_service": MARKER_APP,
                    "namespace": NAMESPACE, "duration": {"secs": 600, "nanos": 0},
                    "injected_by": "", "reason": "p9-default-marker-fault",
                    "acknowledged": true,
                }),
            )
            .await;
        assert!(status.is_success(), "seeding a fault: {status} {body}");
        cluster.seed_rehearsal(&deployer).await;
        let listed = cluster.faults().await;
        assert_eq!(listed.len(), 1, "one seeded fault: {listed:?}");
        cluster.seeded.fault = listed[0].to_string();
        cluster
    }

    /// A deployment of the marker app that waits for a job to run first,
    /// which nothing here runs, so it stays in flight. Its job's run is
    /// granted to `node-1`, and then the outcome on that node is recorded
    /// as unknown, which is what a replay is for.
    async fn seed_deployment(&mut self) {
        use crate::meat::task_array_store::TaskArrayWrite;
        let operation = "9".repeat(32);
        let config = crate::config::Config::parse(&format!(
            "[app.{MARKER_APP}]\nimage = \"{MARKER}-image:2\"\n\n\
             [job.{MARKER}-migrate]\nimage = \"{MARKER}-migrate:1\"\n\
             run_before = ['app.{MARKER_APP}']\n"
        ))
        .unwrap();
        let runs_before: Vec<u64> = self.run_ids().await;
        self.write_task_array(TaskArrayWrite::DeployBegin {
            operation_id: operation.clone(),
            config: Box::new(config),
            declared_images: BTreeMap::new(),
            now_epoch_secs: crate::meat::batch_ids::epoch_now_secs(),
        })
        .await;
        let mut runs = self.run_ids().await;
        runs.retain(|id| !runs_before.contains(id));
        assert_eq!(runs.len(), 1, "the deployment admitted its one job");
        let node = crate::meat::NodeId::new("node-1");
        self.write_task_array(TaskArrayWrite::Sync {
            now_epoch_secs: crate::meat::batch_ids::epoch_now_secs(),
            batch_id: runs[0],
            results: Vec::new(),
            grants: vec![(
                node.clone(),
                crate::meat::index_set::IndexRangeSet::from_range(0..=0),
            )],
        })
        .await;
        self.write_task_array(TaskArrayWrite::Unknown {
            batch_id: runs[0],
            node: node.clone(),
        })
        .await;
        let arrays = self.council.desired_state().await.task_arrays;
        self.seeded.replay_digest = arrays
            .owner_fingerprint(runs[0], &node)
            .expect("node-1 holds the run's grant");
        self.seeded.run = runs[0].to_string();
        self.seeded.operation = operation;
    }

    /// An image pushed to the marker app's repository, and a failover
    /// address.
    async fn seed_image_and_address(&self) {
        use crate::pickle::types::{Digest, ImageManifest, LayerDescriptor, ManifestCommit};
        let commit = ManifestCommit {
            observed_gc_generation: 0,
            manifest: ImageManifest {
                digest: Digest::from_sha256_hex(&"d".repeat(64)),
                config: LayerDescriptor {
                    digest: Digest::from_sha256_hex(&"c".repeat(64)),
                    size: 100,
                    media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                    platform: None,
                },
                layers: Vec::new(),
                repository: format!("{NAMESPACE}/{MARKER_APP}"),
                tags: std::collections::BTreeSet::new(),
                total_size: 100,
                pushed_at: SystemTime::UNIX_EPOCH,
                pushed_by: 1,
                signature: None,
            },
            tag: "v1".to_string(),
            holder_nodes: std::collections::BTreeSet::from([1]),
        };
        self.write(
            "an image",
            crate::council::RaftRequest::ManifestCommit(commit),
        )
        .await;
        let address = crate::address::AddressChange::Declare {
            name: crate::address::AddressName::try_from("front".to_string())
                .expect("a valid address name"),
            spec: crate::address::AddressSpec {
                network: crate::address::AddressNetwork {
                    address: "192.0.2.80".parse().unwrap(),
                    prefix: 24,
                },
                serves: crate::address::AddressPurpose::Ingress,
            },
        };
        self.write(
            "an address",
            crate::council::RaftRequest::Address(Box::new(address)),
        )
        .await;
    }

    /// A move in flight for an app in `default`, and a GitOps sync that
    /// owns another and failed on a third's file.
    async fn seed_move_and_gitops(&self) {
        use crate::council::RaftRequest;
        use crate::lettuce::types::{
            CommitInfo, GitOpsConfig, SignatureStatus, StoredGitOpsConfig, SyncPhase, SyncState,
        };
        let app_id = crate::meat::AppId::new(MARKER_VOLUME_APP, NAMESPACE);
        let spec: crate::config::app::AppSpec =
            toml::from_str("image = \"db:1\"\n[[volumes]]\npath = \"/data\"\n").unwrap();
        self.write(
            "an app with a volume",
            RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(spec),
            },
        )
        .await;
        let expected_log_id = self.council.desired_state().await.last_applied_log;
        self.write(
            "its placement",
            RaftRequest::SchedulingDecisions {
                expected_log_id,
                decisions: vec![crate::meat::SchedulingDecision {
                    app_id: app_id.clone(),
                    placements: vec![crate::meat::Placement {
                        node_id: crate::meat::NodeId::new("node-1"),
                        resources: crate::meat::Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }],
            },
        )
        .await;
        self.write(
            "a move",
            RaftRequest::Move(Box::new(crate::moves::MoveChange::Request {
                replica: crate::moves::Replica {
                    app: app_id,
                    ordinal: 0,
                },
                source: crate::meat::NodeId::new("node-1"),
                target: crate::meat::NodeId::new("node-2"),
                mode: crate::moves::MoveMode::Cold,
                requested_by: "p9-admin".into(),
                cause: crate::moves::MoveCause::Operator,
                transport: crate::moves::VolumeTransport::NodeCertificates,
                at_unix_ms: 1,
                council_id: "c1".into(),
                restore: None,
            })),
        )
        .await;

        let config: GitOpsConfig =
            toml::from_str("repo = \"https://git.example.com/platform/cluster.git\"\n").unwrap();
        self.write(
            "a GitOps configuration",
            RaftRequest::GitOpsConfigSet {
                config: Some(Box::new(StoredGitOpsConfig::seal(&config, None).unwrap())),
                seed: false,
            },
        )
        .await;
        let term = self.council.metrics().borrow().current_term;
        let owned: crate::config::app::AppSpec = toml::from_str("image = \"x:1\"\n").unwrap();
        self.write(
            "an app GitOps owns",
            RaftRequest::GitOpsWrite {
                term,
                change: Box::new(RaftRequest::AppSpec {
                    app_id: crate::meat::AppId::new(MARKER_GITOPS_APP, NAMESPACE),
                    spec: Box::new(owned),
                }),
            },
        )
        .await;
        self.write(
            "a GitOps sync",
            RaftRequest::GitOpsSyncUpdate(Box::new(SyncState {
                last_applied_commit: Some(CommitInfo {
                    sha: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".into(),
                    message: format!("{MARKER}: add the marker app"),
                    author: "p9".into(),
                    timestamp: 5,
                    signature: SignatureStatus::NotChecked,
                }),
                phase: SyncPhase::Error,
                last_sync_at: Some(10),
                last_attempt_at: Some(20),
                consecutive_failures: 1,
                last_error: Some(format!("default/{MARKER}.toml: unknown field")),
                coordinator_node_id: Some("node-1".into()),
                ..SyncState::default()
            })),
        )
        .await;
    }

    /// A rehearsal of the marker app's restore, still running, on a test
    /// lease of its own. The record is written as the node that runs a
    /// rehearsal writes it; no archive is read and no copy starts.
    async fn seed_rehearsal(&self, owner: &Credential) {
        let lease_id = self
            .seed(
                "/v1/test/leases",
                owner,
                serde_json::json!({"ttl_seconds": 60}),
                "lease_id",
            )
            .await;
        let lease = self.council.desired_state().await.test_leases[&lease_id].clone();
        let record = crate::rehearsal::RehearsalRecord {
            id: "0a0b0c0d".to_string(),
            namespace: NAMESPACE.to_string(),
            app: MARKER_APP.to_string(),
            lease_id,
            scratch_namespace: lease.namespace,
            node: None,
            requested_by: lease.owner_name,
            owner_id: lease.owner_id,
            lease_expires_at_unix_ms: lease.expires_at_unix_ms,
            copy_digest: "0".repeat(64),
            started_at_unix_ms: lease.issued_at_unix_ms,
            finished_at_unix_ms: None,
            from: "file:///nonexistent".to_string(),
            archives: vec![crate::rehearsal::RehearsedArchive {
                volume: "/data".to_string(),
                manifest: format!("{NAMESPACE}/{MARKER_APP}/node-1/data/manifests/1.json"),
                taken_at_unix_ms: 1,
            }],
            validation: crate::rehearsal::Validation::Health,
            outcome: crate::rehearsal::Outcome::Running,
            timings: Default::default(),
            cleanup: crate::rehearsal::Cleanup::Pending,
            untested: Vec::new(),
        };
        self.write(
            "a rehearsal",
            crate::council::RaftRequest::Rehearsal(Box::new(record)),
        )
        .await;
    }

    /// Write `request` to the council, which must not refuse it.
    async fn write(&self, what: &str, request: crate::council::RaftRequest) {
        let answer = self.council.write(request).await.unwrap();
        assert!(
            !matches!(answer, crate::council::CouncilResponse::Refused { .. }),
            "seeding {what}: {answer:?}"
        );
    }

    async fn run_ids(&self) -> Vec<u64> {
        let arrays = self.council.desired_state().await.task_arrays;
        arrays.jobs().runs().map(|(id, _)| id).collect()
    }

    async fn write_task_array(&self, write: crate::meat::task_array_store::TaskArrayWrite) {
        let what = format!("{write:?}");
        let answer = self
            .council
            .write(crate::council::RaftRequest::TaskArray(Box::new(write)))
            .await
            .unwrap();
        assert!(
            !matches!(answer, crate::council::CouncilResponse::Refused { .. }),
            "seeding {}: {answer:?}",
            what.chars().take(60).collect::<String>()
        );
    }

    /// The ids of the faults an unscoped reader is shown.
    async fn faults(&self) -> Vec<u64> {
        let (status, body) = self
            .send(
                &Call {
                    method: reqwest::Method::GET,
                    path: "/v1/fault".to_string(),
                    body: String::new(),
                    content_type: None,
                    websocket: false,
                },
                &Credential::bearer(&self.reader),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let faults: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        faults
            .iter()
            .filter_map(|fault| fault["id"].as_u64())
            .collect()
    }

    /// Make an object through the API as its own caller, and return the id
    /// in the answer's `field`.
    async fn seed(
        &self,
        path: &str,
        credential: &Credential,
        body: serde_json::Value,
        field: &str,
    ) -> String {
        let call = Call {
            method: reqwest::Method::POST,
            path: path.to_string(),
            body: body.to_string(),
            content_type: JSON,
            websocket: false,
        };
        let (status, answer) = self.send(&call, credential).await;
        assert!(status.is_success(), "seeding {path}: {status} {answer}");
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        // The id is at the top of the answer, or one object down.
        let found = std::iter::once(&answer)
            .chain(
                answer
                    .as_object()
                    .into_iter()
                    .flat_map(|fields| fields.values()),
            )
            .map(|value| &value[field])
            .find(|value| !value.is_null());
        match found {
            Some(serde_json::Value::String(id)) => id.clone(),
            Some(serde_json::Value::Number(id)) => id.to_string(),
            _ => panic!("seeding {path}: no {field} in {answer}"),
        }
    }

    /// Send `call` with `credential` and read the status and the start of
    /// the body.
    async fn send(&self, call: &Call, credential: &Credential) -> (StatusCode, String) {
        let (status, body, _) = self.send_whole(call, credential).await;
        (status, body)
    }

    /// [`Cluster::send`], with whether the whole body was read. A body
    /// that didn't end within a second, or broke off, isn't whole, and
    /// what was read of it is lost.
    async fn send_whole(&self, call: &Call, credential: &Credential) -> (StatusCode, String, bool) {
        self.send_whole_to(self.address, call, credential).await
    }

    /// [`Cluster::send_whole`], to the node that listens on `address`.
    async fn send_whole_to(
        &self,
        address: std::net::SocketAddr,
        call: &Call,
        credential: &Credential,
    ) -> (StatusCode, String, bool) {
        if call.websocket {
            return (
                websocket_status(address, call, credential).await,
                String::new(),
                true,
            );
        }
        let mut request = self
            .client
            .request(
                call.method.clone(),
                format!("http://{address}{}", call.path),
            )
            .body(call.body.clone());
        if let Some(content_type) = call.content_type {
            request = request.header("content-type", content_type);
        }
        if let Some(bearer) = &credential.bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        if let Some(peer) = credential.peer {
            request = request.header(PEER_HEADER, peer);
        }
        let response = tokio::time::timeout(Duration::from_secs(20), request.send())
            .await
            .unwrap_or_else(|_| panic!("{} {} timed out", call.method, call.path))
            .unwrap();
        let status = response.status();
        // A stream an allowed caller opened never ends; its first second
        // is enough to tell it from a refusal.
        let body = tokio::time::timeout(Duration::from_secs(1), response.text())
            .await
            .ok()
            .and_then(Result::ok);
        let whole = body.is_some();
        (status, body.unwrap_or_default(), whole)
    }

    /// Mint a token the way `relish token create` leaves one: in the
    /// council and in the auth layer's list. Returns its secret.
    async fn mint(
        &self,
        name: &str,
        role: ApiRole,
        kind: TokenKind,
        expires_at: Option<SystemTime>,
    ) -> String {
        let mut created = create_token(name, role, TokenScope::default(), expires_at).unwrap();
        created.token.kind = kind;
        self.council
            .write(crate::council::RaftRequest::CreateApiToken(
                created.token.clone(),
            ))
            .await
            .unwrap();
        self.tokens.write().await.push(created.token);
        created.plaintext
    }

    /// Mint a Deployer token that `edit` has changed: its kind, its scope,
    /// a grant.
    async fn mint_with(&self, name: &str, edit: impl FnOnce(&mut ApiToken)) -> String {
        let mut created =
            create_token(name, ApiRole::Deployer, TokenScope::default(), None).unwrap();
        edit(&mut created.token);
        self.council
            .write(crate::council::RaftRequest::CreateApiToken(
                created.token.clone(),
            ))
            .await
            .unwrap();
        self.tokens.write().await.push(created.token);
        created.plaintext
    }

    /// POST `body` to `path` as `bearer` and parse the answer.
    async fn post(
        &self,
        path: &str,
        bearer: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let call = Call {
            method: reqwest::Method::POST,
            path: path.to_string(),
            body: body.to_string(),
            content_type: JSON,
            websocket: false,
        };
        let (status, text) = self.send(&call, &Credential::bearer(bearer)).await;
        let answer = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
        (status, answer)
    }

    /// Propose scaling `api` to `replicas` as `bearer`.
    async fn propose_scale(&self, bearer: &str, replicas: u32) -> (StatusCode, serde_json::Value) {
        self.post(
            "/v1/proposals",
            bearer,
            serde_json::json!({
                "kind": "scale", "namespace": NAMESPACE, "app": "api", "replicas": replicas,
                "reason": "promise 9",
            }),
        )
        .await
    }

    /// The state of proposal `id`, as the council holds it.
    async fn proposal_state(&self, id: &serde_json::Value) -> String {
        let (status, body) = self
            .send(
                &Call {
                    method: reqwest::Method::GET,
                    path: format!("/v1/proposals/{id}"),
                    body: String::new(),
                    content_type: None,
                    websocket: false,
                },
                &Credential::bearer(&self.reader),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        view["state"].as_str().unwrap_or_default().to_string()
    }

    async fn snapshot(&self) -> Snapshot {
        snapshot_of(
            &self.council,
            &self.tokens,
            &self.agent,
            &self.agent_commands,
        )
        .await
    }

    async fn stop(self) {
        self.stop.cancel();
        for follower in &self.followers {
            follower.shutdown().await.unwrap();
        }
        self.council.shutdown().await.unwrap();
    }
}

/// `WebSocketUpgrade` rejects a request that isn't a real handshake
/// before the handler runs, so a WebSocket row needs an actual client.
async fn websocket_status(
    address: std::net::SocketAddr,
    call: &Call,
    credential: &Credential,
) -> StatusCode {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{address}{}", call.path)
        .into_client_request()
        .unwrap();
    if let Some(bearer) = &credential.bearer {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    }
    if let Some(peer) = credential.peer {
        request
            .headers_mut()
            .insert(PEER_HEADER, peer.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((mut socket, response)) => {
            let _ = socket.close(None).await;
            response.status()
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response.status(),
        Err(other) => panic!("websocket handshake failed: {other:?}"),
    }
}

/// One node's [`Snapshot`]: its council member's state, the token list its
/// auth layer checks, its agent's instances and the count of acting commands
/// its API sent that agent.
async fn snapshot_of(
    council: &crate::council::CouncilNode,
    tokens: &crate::sesame::auth::TokenStore,
    agent: &mpsc::Sender<AgentCommand>,
    agent_commands: &AtomicU64,
) -> Snapshot {
    let council = serde_json::to_value(council.desired_state().await)
        .expect("the council's state serialises");
    let tokens = tokens.read().await.clone();
    let (response, reply) = oneshot::channel();
    agent
        .send(AgentCommand::Status { response })
        .await
        .expect("the agent is running");
    let mut instances = serde_json::to_value(reply.await.expect("the agent answers")).unwrap();
    // Ages move with the clock, not with a request.
    for instance in instances.as_array_mut().into_iter().flatten() {
        if let Some(fields) = instance.as_object_mut() {
            fields.remove("age_seconds");
            fields.remove("status_age_ms");
        }
    }
    Snapshot {
        council,
        tokens,
        instances,
        agent_commands: agent_commands.load(Ordering::SeqCst),
    }
}

/// How many requests the worker has sent the leader, by the credential
/// they carried.
#[derive(Debug, Clone, Default)]
struct Asked {
    /// With the cluster's service token: the leader answers these whole.
    as_the_node: Arc<AtomicU64>,
    /// With anything else, which is the caller's own credential passed on:
    /// the leader judges the caller itself.
    as_the_caller: Arc<AtomicU64>,
    /// The method and path of each request sent as the node, in order.
    // A std mutex: the counting layer takes it in a synchronous closure,
    // for one push, and never across an await.
    sent_as_the_node: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Asked {
    /// What was sent as the node from the `from`th such request on.
    fn sent_as_the_node_since(&self, from: u64) -> Vec<String> {
        let sent = self
            .sent_as_the_node
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sent.iter().skip(from as usize).cloned().collect()
    }

    fn now(&self) -> (u64, u64) {
        (
            self.as_the_node.load(Ordering::SeqCst),
            self.as_the_caller.load(Ordering::SeqCst),
        )
    }
}

/// The name of the node outside the council.
const WORKER_NODE: &str = "node-9";

/// A second node of a [`Cluster`]: one outside its council, or a follower
/// with a seat on it. It has the cluster's tokens and service token, an
/// agent of its own that runs nothing, and a membership table that lists
/// itself and the leader.
///
/// A node outside the council is what every node past the council's size
/// is. Its council member is never initialised, so its copy of the state
/// is empty for ever, and it learns who leads from the gossip directory
/// alone. What it knows of `default` it has to ask the leader for.
///
/// A follower holds a copy of the council's state, which Raft keeps up to
/// date, and learns who leads from Raft. It can't write: a write it is
/// asked for goes to the leader.
///
/// Either node reaches the leader through a port of its own, which counts
/// what it is sent ([`Asked`]). That hop is plain HTTP with a bearer token;
/// no node certificate is presented on it.
struct SecondNode {
    address: std::net::SocketAddr,
    council: Arc<crate::council::CouncilNode>,
    owns_council: bool,
    /// "the worker" or "the follower", for messages.
    what: &'static str,
    agent: mpsc::Sender<AgentCommand>,
    agent_commands: Arc<AtomicU64>,
    stop: CancellationToken,
    /// The requests this node sent the leader.
    asked: Asked,
    _directory: tokio::sync::watch::Sender<crate::mustard::directory::NodeDirectory>,
    _logs: tempfile::TempDir,
}

impl SecondNode {
    async fn outside_the_council(cluster: &Cluster) -> Self {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        let council = Arc::new(
            crate::council::CouncilNode::new(
                9,
                crate::council::types::CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(9, InMemoryRaftRouter::new()),
                MemLogStore::new(),
                crate::council::state_machine::CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        Self::start(cluster, council, WORKER_NODE, true).await
    }

    /// The second voter of a cluster made by
    /// [`Cluster::start_with_followers`], once it holds everything the
    /// leader has committed.
    async fn follower(cluster: &Cluster) -> Self {
        let council = Arc::clone(&cluster.followers[0]);
        // The last entry each has applied says it: the two copies hold the
        // same things, but a map of them serialises in its own order.
        let leaders = cluster.council.desired_state().await.last_applied_log;
        tokio::time::timeout(Duration::from_secs(20), async {
            while council.desired_state().await.last_applied_log != leaders {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the follower catches up with the leader");
        Self::start(cluster, council, "node-2", false).await
    }

    async fn start(
        cluster: &Cluster,
        council: Arc<crate::council::CouncilNode>,
        name: &str,
        owns_council: bool,
    ) -> Self {
        let stop = CancellationToken::new();
        let logs = tempfile::tempdir().unwrap();
        let (agent, counted, agent_commands) = counted_agent(&stop, &logs.path().join("volumes"));
        let membership = Arc::new(RwLock::new(Vec::new()));
        let log_store = crate::ketchup::log_store::LogStore::new(logs.path().to_path_buf());
        // The leader again, on the port the worker knows it by, so every
        // request one node sends the other is counted, by whose credential
        // it carries.
        let asked = Asked::default();
        let (counting, service_token) = (asked.clone(), cluster.node.bearer.clone());
        let leader = serve(
            cluster.router.clone().layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let bearer = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.strip_prefix("Bearer "));
                    let counter = if bearer.is_some() && bearer == service_token.as_deref() {
                        counting
                            .sent_as_the_node
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(format!("{} {}", request.method(), request.uri().path()));
                        &counting.as_the_node
                    } else {
                        &counting.as_the_caller
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    next.run(request)
                },
            )),
            &stop,
        )
        .await;
        // What gossip tells a node: who leads, and where its API is. A
        // follower knows who leads from Raft, and reads only the address.
        let term = cluster.council.metrics().borrow().current_term;
        let (directory, watching) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory {
                endpoints: std::collections::HashMap::from([(
                    crate::meat::NodeId::new("node-1"),
                    crate::mustard::directory::NodeEndpoints {
                        api_address: leader,
                        reporting_address: leader,
                    },
                )]),
                leader: Some(crate::mustard::message::LeaderHint {
                    node_id: crate::meat::NodeId::new("node-1"),
                    term,
                    recovery_epoch: 0,
                    api_address: leader,
                    reporting_address: leader,
                }),
                ..Default::default()
            });
        let mut state = api_state(
            counted,
            None,
            Some(Arc::new(RwLock::new(log_store))),
            Some(Arc::new(RwLock::new(
                crate::bun::agent::DeployHistory::default(),
            ))),
            None,
            None,
            Some(Arc::clone(&council)),
            Some(Arc::clone(&cluster.tokens)),
            cluster.node.bearer.clone(),
            None,
            Some(Arc::clone(&membership)),
            None,
            None,
            9117,
            Some(Arc::new(RwLock::new(crate::bun::events::EventStore::new()))),
            None,
            None,
            "default".to_string(),
            Some(name.to_string()),
            crate::bun::build_runner::BuildSettings::with_timeout(900),
            crate::cluster::ClusterHttp::plaintext(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            capabilities(),
            crate::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
        );
        // As `bun` sets it: forwarding reads the directory from the state.
        state.directory = Some(watching);
        let app = router_from_state(state, None);
        let (home, foreign) = &cluster.certificates;
        let address = serve(with_peer_certificates(app, home, foreign), &stop).await;
        *membership.write().await = [("node-1", leader), (name, address)]
            .into_iter()
            .map(|(name, address)| NodeMembershipInfo {
                node_id: crate::meat::NodeId::new(name),
                address,
                api_advertised: true,
                jobs: None,
            })
            .collect();
        Self {
            address,
            council,
            owns_council,
            what: if owns_council {
                "the worker"
            } else {
                "the follower"
            },
            agent,
            agent_commands,
            stop,
            asked,
            _directory: directory,
            _logs: logs,
        }
    }

    async fn snapshot(&self, cluster: &Cluster) -> Snapshot {
        snapshot_of(
            &self.council,
            &cluster.tokens,
            &self.agent,
            &self.agent_commands,
        )
        .await
    }

    /// Stop the node. A follower's council member is the cluster's to shut
    /// down.
    async fn stop(self) {
        self.stop.cancel();
        if self.owns_council {
            self.council.shutdown().await.unwrap();
        }
    }
}

/// The caller a row is for: the least credential the matrix says it
/// answers.
fn rightful(cluster: &Cluster, route: &Route) -> Credential {
    match route.principal {
        RoutePrincipal::Public => Credential::default(),
        RoutePrincipal::AnyToken => Credential::bearer(&cluster.reader),
        RoutePrincipal::Deployer => Credential::bearer(&cluster.deployer),
        RoutePrincipal::Admin => Credential::bearer(&cluster.admin),
        RoutePrincipal::System => cluster.node.clone(),
    }
}

fn row(route: &Route) -> String {
    format!(
        "{} {}",
        format!("{:?}", route.method).to_uppercase(),
        route.path
    )
}

/// Why a row's own caller, sending the same request, isn't answered with
/// a success in this harness. It got past the token and role checks: the
/// status is never a 401, a 415 or a 422.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stop {
    /// The row needs more than a bearer token from its own caller: a
    /// browser session with its anti-forgery token, or the very principal
    /// that made the object.
    NeedsMoreThanAToken,
    /// The part of Bun that would do the work isn't running in this
    /// harness: an upgrade manager, a scheduler, gossip, Buildah, a rollup
    /// store, GitOps, the key that wraps secrets.
    NotRunningHere,
    /// The move, address, policy, snapshot, run or build the request names
    /// doesn't exist here.
    NoSuchObject,
    /// The cluster's state rules it out: the node already leads, the app
    /// still runs, an earlier row's own caller already decided the
    /// proposal.
    StateForbidsIt,
    /// The test's request isn't complete enough for the handler: it wants
    /// a real certificate request, an archive, a log file's name. The
    /// access checks came first and passed.
    RequestIncomplete,
    /// A node asked about something that isn't its own to ask about. The
    /// handler checks that after it has checked the caller is a node.
    NotThisNodesToAsk,
    /// See [`ExceptionReason::NodeMessageNotBuilt`].
    NodeMessageNotBuilt,
}

/// The rows whose own caller doesn't get a success, with the exact status
/// and why. Every other row's own caller does. A row that starts or stops
/// succeeding fails the test until this table says so.
const CONTROL_STOPS: &[(Method, &str, u16, Stop)] = &[
    (
        Method::Post,
        "/ui/proposal/{id}/approve",
        403,
        Stop::NeedsMoreThanAToken,
    ),
    (
        Method::Post,
        "/ui/proposal/{id}/reject",
        403,
        Stop::NeedsMoreThanAToken,
    ),
    (
        Method::Post,
        "/ui/proposal/{id}/undo",
        403,
        Stop::NeedsMoreThanAToken,
    ),
    (Method::Get, "/v1/readiness", 503, Stop::NotRunningHere),
    (
        Method::Post,
        "/v1/release/{app}/{namespace}",
        409,
        Stop::StateForbidsIt,
    ),
    (
        Method::Post,
        "/v1/exec/{app}/{namespace}",
        404,
        Stop::NoSuchObject,
    ),
    (
        Method::Get,
        "/v1/ws/exec/{app}/{namespace}",
        400,
        Stop::RequestIncomplete,
    ),
    (
        Method::Get,
        "/v1/port-forward/{app}/{namespace}",
        400,
        Stop::StateForbidsIt,
    ),
    (
        Method::Get,
        "/v1/ws/port-forward/{app}/{namespace}",
        400,
        Stop::RequestIncomplete,
    ),
    (
        Method::Post,
        "/v1/cluster/renew",
        400,
        Stop::RequestIncomplete,
    ),
    (
        Method::Post,
        "/v1/cluster/trust-ack",
        409,
        Stop::StateForbidsIt,
    ),
    (
        Method::Post,
        "/v1/cluster/workload-csr",
        403,
        Stop::NotThisNodesToAsk,
    ),
    (
        Method::Post,
        "/v1/registry/propose",
        403,
        Stop::NotThisNodesToAsk,
    ),
    (
        Method::Post,
        "/v1/registry/query",
        403,
        Stop::NotThisNodesToAsk,
    ),
    (Method::Post, "/v1/path", 404, Stop::NotRunningHere),
    (
        Method::Get,
        "/v1/test/leases/{id}",
        403,
        Stop::NeedsMoreThanAToken,
    ),
    (
        Method::Get,
        "/v1/cluster/capacity",
        503,
        Stop::NotRunningHere,
    ),
    (
        Method::Get,
        "/v1/nodes/{node}/relay/{*path}",
        503,
        Stop::NotRunningHere,
    ),
    (
        Method::Post,
        "/v1/nodes/{node}/relay/{*path}",
        404,
        Stop::NotRunningHere,
    ),
    (Method::Post, "/v1/upgrade/apply", 409, Stop::NotRunningHere),
    (Method::Get, "/v1/upgrade/status", 503, Stop::NotRunningHere),
    (
        Method::Post,
        "/v1/upgrade/rollback",
        409,
        Stop::NotRunningHere,
    ),
    (
        Method::Post,
        "/v1/upgrade/start",
        400,
        Stop::RequestIncomplete,
    ),
    (Method::Post, "/v1/upgrade/resume", 404, Stop::NoSuchObject),
    (Method::Post, "/v1/upgrade/abort", 404, Stop::NoSuchObject),
    (
        Method::Post,
        "/v1/upgrade/cluster-rollback",
        503,
        Stop::NotRunningHere,
    ),
    (Method::Post, "/v1/os/stage", 409, Stop::NoSuchObject),
    (Method::Get, "/v1/os/boot-logs", 409, Stop::NoSuchObject),
    (Method::Post, "/v1/os/boot-logs", 409, Stop::NoSuchObject),
    (
        Method::Post,
        "/v1/os/rollout/start",
        503,
        Stop::NotRunningHere,
    ),
    (
        Method::Post,
        "/v1/os/rollout/resume",
        404,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/os/rollout/abort",
        404,
        Stop::NoSuchObject,
    ),
    (Method::Post, "/v1/cluster/elect", 409, Stop::StateForbidsIt),
    (
        Method::Post,
        "/v1/acme/settings",
        400,
        Stop::RequestIncomplete,
    ),
    (
        Method::Post,
        "/v1/addresses/{name}/delete",
        409,
        Stop::NoSuchObject,
    ),
    (Method::Get, "/v1/resilience", 503, Stop::NotRunningHere),
    (Method::Post, "/v1/moves", 409, Stop::StateForbidsIt),
    (
        Method::Post,
        "/v1/moves/restore",
        400,
        Stop::RequestIncomplete,
    ),
    (
        Method::Post,
        "/v1/moves/{id}/cancel",
        409,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/moves/{id}/resolve",
        409,
        Stop::NoSuchObject,
    ),
    (
        Method::Get,
        "/v1/moves/{id}/volumes",
        404,
        Stop::NoSuchObject,
    ),
    (
        Method::Get,
        "/v1/moves/{id}/volumes/chunk",
        400,
        Stop::RequestIncomplete,
    ),
    (Method::Post, "/v1/rehearsals", 400, Stop::RequestIncomplete),
    (
        Method::Post,
        "/v1/rehearsals/{id}/finish",
        404,
        Stop::NoSuchObject,
    ),
    (Method::Post, "/v1/standby/report", 409, Stop::NoSuchObject),
    (Method::Post, "/v1/standby/cut", 404, Stop::NoSuchObject),
    (Method::Get, "/v1/standby/stream", 404, Stop::NoSuchObject),
    (
        Method::Post,
        "/v1/policies/{name}/delete",
        404,
        Stop::NoSuchObject,
    ),
    (Method::Post, "/v1/leases/break", 404, Stop::NoSuchObject),
    (
        Method::Post,
        "/v1/proposals/{id}/reject",
        409,
        Stop::StateForbidsIt,
    ),
    (
        Method::Post,
        "/v1/proposals/{id}/withdraw",
        409,
        Stop::StateForbidsIt,
    ),
    (Method::Post, "/v1/chaos/reserve", 503, Stop::NotRunningHere),
    (
        Method::Post,
        "/v1/chaos/fence",
        400,
        Stop::NotThisNodesToAsk,
    ),
    (
        Method::Post,
        "/v1/snapshots/{namespace}/{app}",
        404,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/snapshots/{namespace}/{app}/restore",
        409,
        Stop::StateForbidsIt,
    ),
    (
        Method::Delete,
        "/v1/snapshots/{namespace}/{app}/{name}",
        404,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/volumes/failover",
        409,
        Stop::NoSuchObject,
    ),
    (
        Method::Delete,
        "/v1/volumes/{namespace}/{app}",
        409,
        Stop::StateForbidsIt,
    ),
    (Method::Post, "/v1/fault", 400, Stop::StateForbidsIt),
    (
        Method::Post,
        "/v1/discovery/retire",
        415,
        Stop::NodeMessageNotBuilt,
    ),
    (
        Method::Post,
        "/v1/discovery/withdrawn",
        409,
        Stop::StateForbidsIt,
    ),
    (
        Method::Get,
        "/v1/metrics/rollup/owned",
        503,
        Stop::NotRunningHere,
    ),
    (
        Method::Get,
        "/v1/metrics/rollup/reporters",
        503,
        Stop::NotRunningHere,
    ),
    (
        Method::Get,
        "/v1/logs/archive/{name}",
        400,
        Stop::RequestIncomplete,
    ),
    (
        Method::Post,
        "/v1/rollback/{app}/{namespace}",
        404,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/test/leases/retired",
        409,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/rollouts/failed",
        409,
        Stop::StateForbidsIt,
    ),
    (
        Method::Post,
        "/v1/batch/array/sync",
        503,
        Stop::NotRunningHere,
    ),
    (
        Method::Get,
        "/v1/batch/array/{id}/local/results",
        404,
        Stop::NotRunningHere,
    ),
    (
        Method::Get,
        "/v1/batch/array/{id}/local/tasks/{index}/logs",
        404,
        Stop::NotRunningHere,
    ),
    (
        Method::Get,
        "/v1/batch/{id}/tasks/{index}/logs",
        404,
        Stop::StateForbidsIt,
    ),
    (Method::Post, "/v1/build", 503, Stop::NotRunningHere),
    (Method::Post, "/v1/build/run", 503, Stop::NotRunningHere),
    (Method::Post, "/v1/build/track", 409, Stop::NoSuchObject),
    (Method::Post, "/v1/build/sign", 409, Stop::StateForbidsIt),
    (Method::Post, "/v1/identity/sign", 500, Stop::NotRunningHere),
    (Method::Post, "/v1/secret/rotate", 503, Stop::NotRunningHere),
    (
        Method::Post,
        "/v1/ca/rotation/prepare",
        503,
        Stop::NotRunningHere,
    ),
    (
        Method::Post,
        "/v1/ca/rotation/begin",
        409,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/ca/rotation/finalize",
        409,
        Stop::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/identity/signing-key/rotate",
        503,
        Stop::NotRunningHere,
    ),
];

/// What a public row does with a caller who has nothing to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Public {
    /// A read anyone may make (or a logout, which ends only the caller's
    /// own session).
    Open,
    /// The row has a credential of its own (a join token, a pasted API
    /// token, a node's certificate), and answers this status without it.
    WrongCredential(StatusCode),
    /// The row's own check isn't reached in this harness; it answers this
    /// status first.
    NotReached(StatusCode),
}

/// Every public row, so a new one has to say which kind it is.
const PUBLIC_ROWS: &[(Method, &str, Public)] = &[
    (Method::Get, "/v1/health", Public::Open),
    (Method::Get, "/v1/version", Public::Open),
    (Method::Get, "/v1/identity/jwks", Public::Open),
    (Method::Get, "/ui/static/{*path}", Public::Open),
    (Method::Get, "/v1/cluster/ca", Public::Open),
    (Method::Get, "/ui/login", Public::Open),
    (Method::Post, "/ui/logout", Public::Open),
    // The node's agent checks a join token against its cluster, and this
    // agent has none, so a join stops there.
    (
        Method::Post,
        "/v1/cluster/join",
        Public::NotReached(StatusCode::BAD_REQUEST),
    ),
    (
        Method::Get,
        "/v1/cluster/master-key",
        Public::WrongCredential(StatusCode::FORBIDDEN),
    ),
    (
        Method::Post,
        "/ui/session",
        Public::WrongCredential(StatusCode::UNAUTHORIZED),
    ),
    // GitOps isn't configured here, so the signature check isn't reached.
    (
        Method::Post,
        "/v1/gitops/webhook",
        Public::NotReached(StatusCode::SERVICE_UNAVAILABLE),
    ),
];

/// The request a stranger sends a public row: for a row with a credential
/// of its own, one the cluster never issued.
fn public_call(route: &Route, seeded: &Seeded, never_issued: &str) -> Call {
    let mut call = call_for(route, seeded);
    match route.path {
        "/v1/cluster/join" => {
            call.body = serde_json::json!({
                "compatibility": crate::compatibility::CURRENT, "token": never_issued,
                "node_id": "node-9", "csr_b64": "",
            })
            .to_string();
            call.content_type = JSON;
        }
        "/ui/session" => {
            call.body = format!("token={never_issued}");
            call.content_type = Some("application/x-www-form-urlencoded");
        }
        "/v1/gitops/webhook" => {
            call.body = "{}".to_string();
            call.content_type = JSON;
        }
        _ => {}
    }
    call
}

fn in_matrix(method: Method, path: &str) -> bool {
    ROUTE_MATRIX
        .iter()
        .any(|route| route.method == method && route.path == path)
}

/// Every row of the matrix, called by every caller that must not get its
/// way, with the cluster compared before and after each call.
#[tokio::test]
async fn every_route_refuses_every_wrong_caller_and_changes_nothing() {
    let cluster = Cluster::start("p9-matrix").await;
    let mut failures = Vec::new();
    let mut ran: BTreeMap<CallerKind, usize> = BTreeMap::new();
    let mut refused = 0usize;
    let mut answered = 0usize;
    let mut proposed = 0usize;
    let mut not_applicable = 0usize;
    let mut excepted: BTreeMap<ExceptionReason, usize> = BTreeMap::new();
    let mut used_exceptions = vec![false; EXCEPTIONS.len()];
    // What a scoped token's reads carried, and the refusals to compare
    // with what the row's own caller is told.
    let mut scoped_reads = 0usize;
    let mut reader_sees_marker: Vec<String> = Vec::new();
    let mut streamed = vec![false; STREAMS.len()];
    let mut not_searched = vec![false; REFUSALS_NOT_SEARCHED.len()];
    let mut observed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut strange: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut refusals: BTreeMap<(String, u16), Vec<String>> = BTreeMap::new();

    // Two looks at an idle cluster agree, or every comparison below is
    // noise.
    let mut before = cluster.snapshot().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let idle = cluster.snapshot().await;
    assert_eq!(
        idle.changes_since(&before, &[]),
        Vec::<String>::new(),
        "an idle cluster changed between two snapshots"
    );

    // Each broken token is broken the way its name says.
    let read = Call {
        method: reqwest::Method::GET,
        path: "/v1/status".to_string(),
        body: String::new(),
        content_type: None,
        websocket: false,
    };
    for (kind, message) in [
        (CallerKind::NoToken, "missing authorization header"),
        (CallerKind::Nonsense, "invalid token"),
        (CallerKind::NeverIssued, "invalid token"),
        (CallerKind::Expired, "token expired"),
        (CallerKind::Revoked, "invalid token"),
        (CallerKind::RotatedOut, "token rotated"),
        (
            CallerKind::NodeCertificateAlone,
            "missing authorization header",
        ),
    ] {
        let (status, body) = cluster.send(&read, &cluster.credentials[&kind]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{kind:?}: {body}");
        assert!(body.contains(message), "{kind:?} was refused with: {body}");
    }

    for route in ROUTE_MATRIX {
        let call = call_for(route, &cluster.seeded);
        for kind in CallerKind::ALL {
            let expected = expectation(route, kind);
            if let Expectation::NotApplicable(_) = expected {
                not_applicable += 1;
                continue;
            }
            let exception = EXCEPTIONS.iter().position(|(method, path, caller, _)| {
                *method == route.method
                    && *path == route.path
                    && match caller {
                        Some(caller) => *caller == kind,
                        // The 403s the handler itself would answer.
                        None => {
                            kind != CallerKind::ForeignCluster
                                && expected == Expectation::Refused(StatusCode::FORBIDDEN)
                        }
                    }
            });
            let (status, body, whole) =
                cluster.send_whole(&call, &cluster.credentials[&kind]).await;
            let after = cluster.snapshot().await;
            *ran.entry(kind).or_default() += 1;
            // What this call may change: an agent's own bookkeeping, or
            // what a known gap is known to write. Everything else is
            // compared as for every other caller.
            let allowed: &[&str] = match (expected, exception.map(|index| EXCEPTIONS[index].3)) {
                (_, Some(ExceptionReason::KnownGap(issue))) => known_gap_may_change(issue),
                (Expectation::MayPropose, _) => &["proposals", "agent_leases", "last_applied_log"],
                _ => &[],
            };
            let changed = after.changes_since(&before, allowed);
            if !changed.is_empty() {
                failures.push(format!(
                    "{} as {kind:?}: {status}, and it changed {changed:?}",
                    row(route)
                ));
            }
            before = after;
            if let Some(index) = exception {
                used_exceptions[index] = true;
                *excepted.entry(EXCEPTIONS[index].3).or_default() += 1;
                // An exception that is refused after all, or whose answer
                // no longer carries the marker, is out of date.
                if expected == Expectation::Answers && !body.contains(MARKER) {
                    failures.push(format!(
                        "{} as {kind:?} is listed in EXCEPTIONS, but its answer is clean ({status})",
                        row(route)
                    ));
                }
                let by_access_check = status != StatusCode::FORBIDDEN
                    || ACCESS_REFUSALS.iter().any(|message| body.contains(message));
                if expected == Expectation::Refused(status) && by_access_check {
                    failures.push(format!(
                        "{} as {kind:?} is listed in EXCEPTIONS, but it is refused with {status}",
                        row(route)
                    ));
                }
                continue;
            }
            let wrong_status = match expected {
                Expectation::Refused(wanted) => status != wanted,
                Expectation::MayPropose => {
                    status == StatusCode::UNAUTHORIZED
                        || (status == StatusCode::FORBIDDEN && body.contains("agent token"))
                }
                Expectation::Answers | Expectation::NotApplicable(_) => false,
            };
            match expected {
                Expectation::Refused(_) => refused += 1,
                Expectation::Answers => answered += 1,
                Expectation::MayPropose => proposed += 1,
                Expectation::NotApplicable(_) => {}
            }
            if wrong_status {
                failures.push(format!(
                    "{} as {kind:?}: got {status}, expected {expected:?}: {}",
                    row(route),
                    body.chars().take(160).collect::<String>()
                ));
            }
            // A refusal has to be the access check's own. A WebSocket
            // handshake's refusal comes back as a status alone.
            if let Expectation::Refused(_) = expected
                && !call.websocket
                && !BROWSER_FORMS.contains(&(route.method, route.path))
            {
                let known = match status {
                    StatusCode::UNAUTHORIZED => TOKEN_REFUSALS,
                    StatusCode::FORBIDDEN => ACCESS_REFUSALS,
                    _ => &[],
                };
                if !known.is_empty() && !known.iter().any(|message| body.contains(message)) {
                    strange
                        .entry(format!(
                            "{status}: {}",
                            body.chars()
                                .take(100)
                                .collect::<String>()
                                .replace('\n', " ")
                        ))
                        .or_default()
                        .push(format!("{} as {kind:?}", row(route)));
                }
                refusals
                    .entry((row(route), status.as_u16()))
                    .or_default()
                    .push(body.clone());
            }
            // A refusal must not name another tenant's things either.
            if let Expectation::Refused(_) = expected
                && SCOPED_CALLERS.contains(&kind)
                && body.contains(MARKER)
            {
                match REFUSALS_NOT_SEARCHED
                    .iter()
                    .position(|(method, path)| *method == route.method && *path == route.path)
                {
                    Some(index) => not_searched[index] = true,
                    None => failures.push(format!(
                        "{} refused {kind:?} ({status}) with something of `default`'s: {}",
                        row(route),
                        body.chars().take(160).collect::<String>()
                    )),
                }
            }
            // A read must not carry another namespace's things.
            if expected == Expectation::Answers {
                let stream = STREAMS
                    .iter()
                    .position(|(method, path)| *method == route.method && *path == route.path);
                match (whole, stream) {
                    (false, Some(index)) => streamed[index] = true,
                    (false, None) => failures.push(format!(
                        "{} as {kind:?}: the answer ({status}) didn't end, so it can't be read for the marker; is it a stream?",
                        row(route)
                    )),
                    (true, _) => {}
                }
                let carries = body.contains(MARKER);
                match kind {
                    CallerKind::ReadOnly if carries && whole && status.is_success() => {
                        reader_sees_marker.push(row(route))
                    }
                    CallerKind::OtherNamespace
                    | CallerKind::WorkloadScoped
                    | CallerKind::NeighbourApp
                    | CallerKind::NeighbourAppOnly => {
                        scoped_reads += 1;
                        if carries {
                            let at = body.find(MARKER).unwrap_or_default();
                            failures.push(format!(
                                "{} showed {kind:?} something of `default`'s: ...{}",
                                row(route),
                                body[at.saturating_sub(60)..]
                                    .chars()
                                    .take(140)
                                    .collect::<String>()
                            ));
                        }
                    }
                    _ => {}
                }
            }
            if route.principal == RoutePrincipal::AnyToken
                && matches!(
                    kind,
                    CallerKind::OtherNamespace
                        | CallerKind::WorkloadScoped
                        | CallerKind::NeighbourApp
                        | CallerKind::NeighbourAppOnly
                )
            {
                observed
                    .entry(row(route))
                    .or_default()
                    .push(format!("{kind:?}={}", status.as_u16()));
            }
        }
    }

    // The cluster summary's GitOps section is seeded: the unscoped reader
    // is shown the sync's words, and a scoped token no section at all.
    let summary = Call {
        path: "/v1/cluster/summary".to_string(),
        ..read
    };
    for (kind, shown) in [
        (CallerKind::ReadOnly, true),
        (CallerKind::OtherNamespace, false),
    ] {
        let (status, body) = cluster.send(&summary, &cluster.credentials[&kind]).await;
        let gitops = serde_json::from_str::<serde_json::Value>(&body)
            .map(|summary| summary["gitops"].clone())
            .unwrap_or_default();
        if status != StatusCode::OK
            || gitops.to_string().contains(MARKER) != shown
            || gitops["value"].is_null() == shown
        {
            failures.push(format!(
                "the summary's GitOps section, read as {kind:?} ({status}): {gitops}"
            ));
        }
    }

    // The seeded fault outlived every wrong caller's clear.
    let faults = cluster.faults().await;
    if faults.iter().map(u64::to_string).collect::<Vec<_>>() != [cluster.seeded.fault.clone()] {
        failures.push(format!(
            "the seeded fault {} is no longer the one fault listed: {faults:?}",
            cluster.seeded.fault
        ));
    }
    for (message, rows) in &strange {
        failures.push(format!(
            "{} refusals don't read as an access check's ({}): {message}",
            rows.len(),
            rows.join("; ")
        ));
    }

    // The public rows, called by a stranger.
    let never_issued = cluster.credentials[&CallerKind::NeverIssued]
        .bearer
        .clone()
        .unwrap_or_default();
    let mut public_probes = 0usize;
    for route in ROUTE_MATRIX
        .iter()
        .filter(|route| route.principal == RoutePrincipal::Public)
    {
        let Some((_, _, kind)) = PUBLIC_ROWS
            .iter()
            .find(|(method, path, _)| *method == route.method && *path == route.path)
        else {
            failures.push(format!("{} is public and not in PUBLIC_ROWS", row(route)));
            continue;
        };
        let call = public_call(route, &cluster.seeded, &never_issued);
        let (status, body) = cluster.send(&call, &Credential::default()).await;
        let after = cluster.snapshot().await;
        public_probes += 1;
        // The agent is what checks a join token, so a join has to reach it.
        let allowed: &[&str] = match route.path {
            "/v1/cluster/join" => &[AGENT_COMMANDS],
            _ => &[],
        };
        let changed = after.changes_since(&before, allowed);
        if !changed.is_empty() {
            failures.push(format!(
                "{} as a stranger: {status}, and it changed {changed:?}",
                row(route)
            ));
        }
        before = after;
        let wrong = match kind {
            Public::Open => matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            Public::WrongCredential(wanted) | Public::NotReached(wanted) => status != *wanted,
        };
        if wrong {
            failures.push(format!(
                "{} as a stranger: got {status}, expected {kind:?}: {}",
                row(route),
                body.chars().take(160).collect::<String>()
            ));
        }
    }
    cluster.stop().await;

    // The row's own caller, on a second cluster that starts the same, so
    // what an agent proposed above isn't in the way. The same request must
    // get past the token and role checks, and succeed unless CONTROL_STOPS
    // says why not.
    let controls = Cluster::start("p9-controls").await;
    let mut succeeded = 0usize;
    let mut stops: BTreeMap<Stop, usize> = BTreeMap::new();
    let mut table = Vec::new();
    let mut same_status = Vec::new();
    let with_own_caller = || {
        ROUTE_MATRIX
            .iter()
            .filter(|route| route.principal != RoutePrincipal::Public)
    };
    for route in with_own_caller() {
        let call = call_for(route, &controls.seeded);
        let (status, body) = controls.send(&call, &rightful(&controls, route)).await;
        let listed = CONTROL_STOPS
            .iter()
            .find(|(method, path, _, _)| *method == route.method && *path == route.path);
        // Where the row's own caller stops at the status a wrong caller
        // was refused with, the two answers must differ, or the refusal
        // could be the same later check and not the access check.
        if let Some(bodies) = refusals.get(&(row(route), status.as_u16())) {
            same_status.push(row(route));
            if bodies.contains(&body) && !BROWSER_FORMS.contains(&(route.method, route.path)) {
                failures.push(format!(
                    "{} tells a wrong caller exactly what it tells its own caller ({status}): {}",
                    row(route),
                    body.chars()
                        .take(100)
                        .collect::<String>()
                        .replace('\n', " ")
                ));
            }
        }
        let success = status.is_success() || status == StatusCode::SWITCHING_PROTOCOLS;
        if success {
            succeeded += 1;
        } else {
            table.push(format!(
                "    (Method::{:?}, {:?}, {}, Stop::NoSuchObject), // {}",
                route.method,
                route.path,
                status.as_u16(),
                body.chars().take(90).collect::<String>().replace('\n', " ")
            ));
        }
        match (success, listed) {
            (true, None) => {}
            (true, Some(_)) => failures.push(format!(
                "{} now answers its own caller {status}: take it out of CONTROL_STOPS",
                row(route)
            )),
            (false, Some((_, _, wanted, reason))) if *wanted == status.as_u16() => {
                *stops.entry(*reason).or_default() += 1;
            }
            (false, _) => failures.push(format!(
                "{} answers its own caller {status}, which CONTROL_STOPS doesn't say: {}",
                row(route),
                body.chars().take(160).collect::<String>()
            )),
        }
        let message_not_built = EXCEPTIONS.iter().any(|(method, path, _, reason)| {
            *method == route.method
                && *path == route.path
                && *reason == ExceptionReason::NodeMessageNotBuilt
        });
        if !message_not_built
            && matches!(
                status,
                StatusCode::UNAUTHORIZED
                    | StatusCode::UNSUPPORTED_MEDIA_TYPE
                    | StatusCode::UNPROCESSABLE_ENTITY
            )
        {
            failures.push(format!(
                "{} turns its own caller away with {status}: the request is wrong",
                row(route)
            ));
        }
        if HIDDEN_FROM_OTHER_NAMESPACES.contains(&(route.method, route.path))
            && status == StatusCode::NOT_FOUND
        {
            failures.push(format!(
                "{} answers its own caller 404, so a 404 for another namespace proves nothing",
                row(route)
            ));
        }
    }
    controls.stop().await;

    // The tables can't go stale.
    for (index, used) in used_exceptions.iter().enumerate() {
        let (method, path, _, _) = EXCEPTIONS[index];
        assert!(
            in_matrix(method, path),
            "EXCEPTIONS names {method:?} {path}, which the matrix doesn't have"
        );
        assert!(used, "the exception for {method:?} {path} was never used");
    }
    for (method, path) in AGENT_MAY_CALL
        .iter()
        .chain(HIDDEN_FROM_OTHER_NAMESPACES)
        .chain(BROWSER_FORMS)
    {
        assert!(
            in_matrix(*method, path),
            "{method:?} {path} is named in a table, and the matrix doesn't have it"
        );
    }
    for (method, path, _, _) in CONTROL_STOPS {
        assert!(
            in_matrix(*method, path),
            "CONTROL_STOPS names {method:?} {path}, which the matrix doesn't have"
        );
    }
    for route in ROUTE_MATRIX
        .iter()
        .filter(|route| route.principal == RoutePrincipal::AnyToken)
    {
        if scoped_read(route).is_none() {
            failures.push(format!(
                "{} has no entry in SCOPED_READS: (Method::{:?}, {:?}, ...) saw {:?}, reader sees the marker: {}",
                row(route),
                route.method,
                route.path,
                observed.get(&row(route)),
                reader_sees_marker.contains(&row(route))
            ));
        }
    }
    for (method, path, _) in SCOPED_READS {
        assert!(
            ROUTE_MATRIX.iter().any(|route| route.method == *method
                && route.path == *path
                && route.principal == RoutePrincipal::AnyToken),
            "SCOPED_READS names {method:?} {path}, which isn't a row any token may read"
        );
    }
    // A row is only shown to filter where there was something to filter:
    // the unscoped reader's answer succeeded and carried the marker.
    for (method, path, scoped) in SCOPED_READS {
        let seen = reader_sees_marker
            .iter()
            .any(|seen| *seen == format!("{} {path}", format!("{method:?}").to_uppercase()));
        match scoped {
            Scoped::Filters if !seen => failures.push(format!(
                "{method:?} {path} is Filters, but the unscoped reader's answer carried no marker: it is NotSeeded"
            )),
            Scoped::NotSeeded(_) if seen => failures.push(format!(
                "{method:?} {path} is NotSeeded, but the unscoped reader's answer carries the marker: it filters or refuses"
            )),
            _ => {}
        }
    }
    assert!(
        is_issue(REFUSALS_NOT_SEARCHED_ISSUE),
        "REFUSALS_NOT_SEARCHED_ISSUE names no issue"
    );
    for (index, (method, path)) in REFUSALS_NOT_SEARCHED.iter().enumerate() {
        assert!(
            in_matrix(*method, path),
            "REFUSALS_NOT_SEARCHED names {method:?} {path}, which the matrix doesn't have"
        );
        assert!(
            not_searched[index],
            "{method:?} {path} is in REFUSALS_NOT_SEARCHED and its refusals carry no marker"
        );
    }
    for (index, (method, path)) in STREAMS.iter().enumerate() {
        assert!(
            in_matrix(*method, path),
            "STREAMS names {method:?} {path}, which the matrix doesn't have"
        );
        assert!(
            streamed[index],
            "{method:?} {path} is in STREAMS and its answer ended"
        );
    }
    for (method, path, issue) in PARTLY_SEEDED {
        assert!(
            scoped_read_of(*method, path) == Some(Scoped::Filters) && is_issue(issue),
            "PARTLY_SEEDED names {method:?} {path}, which isn't a Filters row, or gives no issue"
        );
    }
    // A known gap always names its issue.
    for (_, _, _, reason) in EXCEPTIONS {
        if let ExceptionReason::KnownGap(issue) = reason {
            assert!(is_issue(issue), "KnownGap({issue:?}) names no issue");
        }
    }
    for (method, path, scoped) in SCOPED_READS {
        if let Scoped::NotSeeded(issue) = scoped {
            assert!(
                !issue.is_empty(),
                "{method:?} {path}: NotSeeded says neither why nor which issue"
            );
        }
    }
    for (method, path, _) in PUBLIC_ROWS {
        assert!(
            ROUTE_MATRIX.iter().any(|route| route.method == *method
                && route.path == *path
                && route.principal == RoutePrincipal::Public),
            "PUBLIC_ROWS names {method:?} {path}, which isn't a public row"
        );
    }

    // The numbers the torture report quotes.
    let combinations: usize = ran.values().sum();
    println!("promise 9: routes {}", ROUTE_MATRIX.len());
    println!("promise 9: caller kinds {}", CallerKind::ALL.len());
    println!("promise 9: combinations run {combinations}");
    for (kind, count) in &ran {
        println!("promise 9:   {kind:?} {count}");
    }
    println!("promise 9: of those, a refusal with an exact status {refused}");
    println!("promise 9: of those, a read the caller may make {answered}");
    println!("promise 9: of those, an agent proposing or taking a lease {proposed}");
    println!(
        "promise 9: of those, status not asserted (exceptions) {}",
        excepted.values().sum::<usize>()
    );
    for (reason, count) in &excepted {
        println!("promise 9:   {reason:?} {count}");
    }
    println!("promise 9: combinations that don't exist {not_applicable}");
    println!(
        "promise 9: answered reads by a scoped token checked for `default`'s marker {scoped_reads}"
    );
    println!(
        "promise 9:   rows where the unscoped reader's answer carries the marker {}",
        reader_sees_marker.len()
    );
    println!(
        "promise 9:   Filters rows with an unseeded part (PARTLY_SEEDED) {}; streams {}",
        PARTLY_SEEDED.len(),
        STREAMS.len()
    );
    println!(
        "promise 9:   rows whose refusal of a scoped token isn't searched (REFUSALS_NOT_SEARCHED, {REFUSALS_NOT_SEARCHED_ISSUE}) {}",
        REFUSALS_NOT_SEARCHED.len()
    );
    let entries = |wanted: fn(&Scoped) -> bool| {
        SCOPED_READS
            .iter()
            .filter(|(_, _, scoped)| wanted(scoped))
            .count()
    };
    println!(
        "promise 9:   SCOPED_READS: refuses {}, filters {}, not tenant data {}, not seeded (check idle) {}",
        entries(|scoped| *scoped == Scoped::Refuses),
        entries(|scoped| *scoped == Scoped::Filters),
        entries(|scoped| matches!(scoped, Scoped::NotTenantData(_))),
        entries(|scoped| matches!(scoped, Scoped::NotSeeded(_))),
    );
    println!(
        "promise 9: rows whose own caller stops at a wrong caller's status {}: {same_status:?}",
        same_status.len()
    );
    println!("promise 9: public rows called by a stranger {public_probes}");
    println!(
        "promise 9: rows whose own caller succeeds with the same request {succeeded} of {}",
        with_own_caller().count()
    );
    for (reason, count) in &stops {
        println!("promise 9:   stopped after the access checks, {reason:?} {count}");
    }
    if table.len() != CONTROL_STOPS.len() {
        println!("CONTROL_STOPS as this run saw it:\n{}", table.join("\n"));
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The council sections a proposal's own bookkeeping lives in. A proposal
/// that is made, refused, withdrawn or left waiting may change these and
/// nothing else.
const PROPOSAL_BOOKKEEPING: &[&str] = &["proposals", "agent_leases", "last_applied_log"];

/// Promise 9, second half: nothing an agent proposes happens until a
/// person, or a policy a person wrote, approves it.
///
/// `proposal_tests` already covers the rules one at a time (an agent can't
/// approve, nobody approves their own, a changed app makes an approval
/// stale, an approve policy applies a small change). This walks the five
/// cases #3420 names against one cluster and compares the whole cluster
/// around each step, not just the field the step is about.
#[tokio::test]
async fn a_proposal_changes_nothing_until_a_person_or_a_policy_approves_it() {
    let cluster = Cluster::start("p9-proposals").await;
    let agent = cluster.credentials[&CallerKind::Agent]
        .bearer
        .clone()
        .unwrap();
    let alice = cluster.admin.clone();
    let bob = cluster.deployer.clone();
    let unchanged = |after: &Snapshot, before: &Snapshot, step: &str| {
        assert_eq!(
            after.changes_since(before, PROPOSAL_BOOKKEEPING),
            Vec::<String>::new(),
            "{step}"
        );
    };

    // Proposing changes the proposals and nothing else.
    let before = cluster.snapshot().await;
    let (status, made) = cluster.propose_scale(&agent, 2).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["state"], "pending", "{made}");
    let id = made["id"].clone();
    let approve = format!("/v1/proposals/{id}/approve");
    let pending = cluster.snapshot().await;
    unchanged(&pending, &before, "an agent's proposal changed the cluster");

    // Approve as the author: an agent can't approve anything.
    let (status, body) = cluster.post(&approve, &agent, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let after = cluster.snapshot().await;
    assert_eq!(after.changes_since(&pending, &[]), Vec::<String>::new());
    assert_eq!(cluster.proposal_state(&id).await, "pending");

    // Let the approver's token expire halfway: it could read the proposal
    // when it was made, and it expires before it approves.
    let expiry = SystemTime::now() + Duration::from_secs(2);
    let carol = cluster
        .mint(
            "p9-carol",
            ApiRole::Deployer,
            TokenKind::Human,
            Some(expiry),
        )
        .await;
    let (status, body) = cluster
        .send(
            &Call {
                method: reqwest::Method::GET,
                path: format!("/v1/proposals/{id}"),
                body: String::new(),
                content_type: None,
                websocket: false,
            },
            &Credential::bearer(&carol),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "carol reads it while valid: {body}");
    let before = cluster.snapshot().await;
    tokio::time::sleep(Duration::from_millis(2_200)).await;
    let (status, body) = cluster.post(&approve, &carol, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.to_string().contains("token expired"), "{body}");
    let after = cluster.snapshot().await;
    assert_eq!(after.changes_since(&before, &[]), Vec::<String>::new());
    assert_eq!(cluster.proposal_state(&id).await, "pending");

    // Change the app between the proposal and the approval: the approval
    // is stale, and the person's change stands.
    // The proposal holds a lease on the app, so the person's change goes
    // in as a write the council accepted, which a lease break ends in too.
    let changed: crate::config::app::AppSpec =
        toml::from_str("image = \"api:1\"\nreplicas = 3").unwrap();
    cluster
        .council
        .write(crate::council::RaftRequest::AppSpec {
            app_id: crate::meat::AppId::new("api", NAMESPACE),
            spec: Box::new(changed),
        })
        .await
        .unwrap();
    let before = cluster.snapshot().await;
    let (status, body) = cluster.post(&approve, &alice, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "stale", "{body}");
    let after = cluster.snapshot().await;
    unchanged(&after, &before, "a stale approval changed the cluster");
    assert_eq!(cluster.proposal_state(&id).await, "failed");

    // Approve twice: the second approval, by the same person or another,
    // applies nothing again.
    let (status, made) = cluster.propose_scale(&agent, 4).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].clone();
    let approve = format!("/v1/proposals/{id}/approve");
    let before = cluster.snapshot().await;
    let (status, body) = cluster.post(&approve, &bob, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "applied", "{body}");
    let applied = cluster.snapshot().await;
    assert!(
        applied
            .changes_since(&before, PROPOSAL_BOOKKEEPING)
            .contains(&"council.apps".to_string()),
        "a person's approval applies the change"
    );
    // The approver asking again gets the outcome; anyone else is told
    // it's decided. The council decides that, so the second person's
    // request is a Raft entry, and one that changes no section.
    for (who, token, wanted, allowed) in [
        ("the same person", &bob, StatusCode::OK, &[][..]),
        (
            "another person",
            &alice,
            StatusCode::CONFLICT,
            &["last_applied_log"][..],
        ),
    ] {
        let (status, body) = cluster.post(&approve, token, serde_json::json!({})).await;
        assert_eq!(status, wanted, "{who}: {body}");
        let again = cluster.snapshot().await;
        assert_eq!(
            again.changes_since(&applied, allowed),
            Vec::<String>::new(),
            "a second approval by {who} changed the cluster"
        );
    }
    assert_eq!(cluster.proposal_state(&id).await, "applied");

    // Approve as the author, when the author is a person.
    let (status, made) = cluster.propose_scale(&bob, 5).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let own = made["id"].clone();
    let before = cluster.snapshot().await;
    let (status, body) = cluster
        .post(
            &format!("/v1/proposals/{own}/approve"),
            &bob,
            serde_json::json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let after = cluster.snapshot().await;
    assert_eq!(after.changes_since(&before, &[]), Vec::<String>::new());
    let (status, body) = cluster
        .post(
            &format!("/v1/proposals/{own}/withdraw"),
            &bob,
            serde_json::json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Ask a policy for something just outside what it allows. The policy
    // approves an agent's scale of an app in `default` to six replicas or
    // fewer.
    let policy = "[policy.agents-scale-default]\napplies_to = 'proposals'\naction = 'approve'\n\
         match = 'author.kind == \"agent\" && proposal.kind == \"scale\" && \
         proposal.namespace == \"default\" && proposal.replicas_to <= 6'\n";
    for (name, spec) in crate::config::Config::parse(policy).unwrap().policy {
        cluster
            .council
            .write(crate::council::RaftRequest::PolicySpec {
                name,
                spec: Box::new(spec),
            })
            .await
            .unwrap();
    }
    let outside: [(&str, &String, serde_json::Value); 3] = [
        (
            "one replica too many",
            &agent,
            serde_json::json!({"kind": "scale", "namespace": NAMESPACE, "app": "api",
                "replicas": 7, "reason": "promise 9"}),
        ),
        (
            "the right size, asked by a person",
            &bob,
            serde_json::json!({"kind": "scale", "namespace": NAMESPACE, "app": "api",
                "replicas": 6, "reason": "promise 9"}),
        ),
        (
            "another kind of change",
            &agent,
            serde_json::json!({"kind": "restart", "namespace": NAMESPACE, "app": "api",
                "reason": "promise 9"}),
        ),
    ];
    for (what, token, body) in outside {
        let before = cluster.snapshot().await;
        let (status, made) = cluster.post("/v1/proposals", token, body).await;
        assert_eq!(status, StatusCode::CREATED, "{what}: {made}");
        assert_eq!(made["state"], "pending", "{what}: {made}");
        // The reaper, which approves what a policy allows, leaves it too.
        crate::bun::proposals::reap_once(
            &cluster.council,
            None,
            "node-1",
            crate::testkit::lease::now_unix_millis(),
        )
        .await
        .unwrap();
        let after = cluster.snapshot().await;
        unchanged(&after, &before, what);
        assert_eq!(
            cluster.proposal_state(&made["id"]).await,
            "pending",
            "{what}"
        );
        let (status, body) = cluster
            .post(
                &format!("/v1/proposals/{}/withdraw", made["id"]),
                token,
                serde_json::json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
    }
    // Just inside, the same policy approves at once: the cases above
    // waited because of what they asked, not because the policy is dead.
    let (status, made) = cluster.propose_scale(&agent, 6).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["state"], "applied", "{made}");
    assert_eq!(
        made["approval"]["approved_by"], "policy:agents-scale-default",
        "{made}"
    );
    cluster.stop().await;
}

/// A real fault on an app in `default`, and an Admin token scoped to
/// another namespace trying every way of clearing it. What counts is that
/// the fault is still listed afterwards. Then node faults, from the callers
/// who may not inject one.
#[tokio::test]
async fn a_token_for_another_namespace_cannot_clear_or_see_a_fault() {
    let cluster = Cluster::start("p9-faults").await;
    let id = cluster.seeded.fault.clone();
    let scoped_admin = cluster.credentials[&CallerKind::OtherNamespace].clone();
    let delete = reqwest::Method::DELETE;
    let get = reqwest::Method::GET;
    // Each attempt: the status, whether the answer may be searched for the
    // marker, and whether the agent may be asked to clear. It is asked for
    // "every fault" and for an id no fault has, and finds nothing of the
    // caller's to clear.
    let attempts = [
        (
            "by id",
            delete.clone(),
            format!("/v1/fault/{id}"),
            403,
            false,
            false,
        ),
        (
            "every fault",
            delete.clone(),
            "/v1/fault".to_string(),
            200,
            true,
            true,
        ),
        (
            "by service",
            delete.clone(),
            format!("/v1/fault?service={MARKER_APP}&namespace={NAMESPACE}"),
            403,
            false,
            false,
        ),
        (
            "an id no fault has",
            delete,
            "/v1/fault/4242".to_string(),
            200,
            true,
            true,
        ),
        (
            "the list",
            get.clone(),
            "/v1/fault".to_string(),
            200,
            true,
            false,
        ),
        (
            "the cluster's list",
            get,
            "/v1/fault?cluster=true".to_string(),
            200,
            true,
            false,
        ),
    ];
    for (what, method, path, wanted, searched, asks_agent) in attempts {
        let before = cluster.snapshot().await;
        let call = Call {
            method,
            path,
            body: String::new(),
            content_type: None,
            websocket: false,
        };
        let (status, body) = cluster.send(&call, &scoped_admin).await;
        let after = cluster.snapshot().await;
        assert_eq!(status.as_u16(), wanted, "{what}: {body}");
        let listed: Vec<String> = cluster.faults().await.iter().map(u64::to_string).collect();
        assert_eq!(
            listed,
            std::slice::from_ref(&id),
            "{what}: the fault is gone after {status}"
        );
        let allowed: &[&str] = if asks_agent { &[AGENT_COMMANDS] } else { &[] };
        assert_eq!(
            after.changes_since(&before, allowed),
            Vec::<String>::new(),
            "{what}"
        );
        if searched {
            assert!(!body.contains(MARKER), "{what}: {body}");
        }
    }

    // Node faults. This cluster's policy has them off: everyone is refused.
    let node_fault = |fault_type: serde_json::Value| {
        serde_json::json!({
            "fault_type": fault_type, "target_service": "", "target_node": "node-1",
            "duration": {"secs": 1, "nanos": 0}, "injected_by": "",
            "reason": "promise 9 node fault", "acknowledged": true,
        })
    };
    let kinds = [
        serde_json::json!({"type": "NodePressure", "cpu_percentage": 1, "memory_percentage": 0}),
        serde_json::json!({"type": "NodeDrain"}),
    ];
    let bearer = |cluster: &Cluster, kind: CallerKind| {
        cluster.credentials[&kind]
            .bearer
            .clone()
            .unwrap_or_default()
    };
    for kind in &kinds {
        for (caller, token) in [
            ("read-only", cluster.reader.clone()),
            ("workload", bearer(&cluster, CallerKind::WorkloadScoped)),
            ("deployer", cluster.deployer.clone()),
            ("scoped admin", bearer(&cluster, CallerKind::OtherNamespace)),
            ("admin", cluster.admin.clone()),
        ] {
            let before = cluster.snapshot().await;
            let (status, body) = cluster
                .post("/v1/fault", &token, node_fault(kind.clone()))
                .await;
            let after = cluster.snapshot().await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{caller}, policy off: {body}"
            );
            assert_eq!(
                after.changes_since(&before, &[]),
                Vec::<String>::new(),
                "{caller}, policy off"
            );
        }
    }
    cluster.stop().await;

    // A cluster whose policy allows node faults, to an unscoped Admin.
    use crate::testkit::safety::{ClusterSafetyClass, ClusterTestPolicy, OperationPermission};
    let allowing = crate::bun::capabilities::StaticCapabilities {
        test_policy: ClusterTestPolicy {
            safety_class: ClusterSafetyClass::Development,
            allowed_operations: std::collections::BTreeSet::from([
                OperationPermission::AlterNodeState,
                OperationPermission::SaturateCapacity,
            ]),
            max_node_pressure_cpu_percent: 80,
            max_node_pressure_memory_percent: 90,
            ..ClusterTestPolicy::default()
        },
        ..crate::bun::capabilities::StaticCapabilities::default()
    };
    let cluster = Cluster::start_with("p9-node-faults", allowing, true).await;
    let console =
        crate::sesame::token::derive_console_token(cluster.node.bearer.as_deref().unwrap())
            .unwrap();
    let granted = cluster
        .mint_with("p9-granted-agent", |token| {
            token.kind = TokenKind::Agent;
            token.scope = scoped(NAMESPACE);
            token.fault_grant = Some(crate::sesame::types::FaultGrant {
                sponsor: "p9-admin".to_string(),
                sponsor_principal: "token:sponsor".to_string(),
            });
        })
        .await;
    // The harness's one-node membership doesn't satisfy a node fault's
    // safety check, so the Admin who may inject one stops there, at a 503.
    let callers = [
        ("read-only", cluster.reader.clone(), StatusCode::FORBIDDEN),
        (
            "workload",
            bearer(&cluster, CallerKind::WorkloadScoped),
            StatusCode::FORBIDDEN,
        ),
        ("deployer", cluster.deployer.clone(), StatusCode::FORBIDDEN),
        ("console", console, StatusCode::FORBIDDEN),
        ("agent with a fault grant", granted, StatusCode::FORBIDDEN),
        (
            "scoped admin",
            bearer(&cluster, CallerKind::OtherNamespace),
            StatusCode::FORBIDDEN,
        ),
        (
            "admin",
            cluster.admin.clone(),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ];
    for kind in &kinds {
        for (caller, token, wanted) in &callers {
            let before = cluster.snapshot().await;
            let (status, body) = cluster
                .post("/v1/fault", token, node_fault(kind.clone()))
                .await;
            let after = cluster.snapshot().await;
            assert_eq!(
                after.changes_since(&before, &[]),
                Vec::<String>::new(),
                "{caller}, policy on: {status}"
            );
            assert_eq!(status, *wanted, "{caller}, policy on: {body}");
            // The scoped Admin is refused for its scope, and not by a
            // later check, which would answer any Admin the same.
            if *caller == "scoped admin" {
                let text = body.to_string();
                assert!(
                    ACCESS_REFUSALS.iter().any(|message| text.contains(message)),
                    "{caller}, policy on: {body}"
                );
            }
        }
    }
    cluster.stop().await;
}

/// The writes whose break-lease header takes over a namespace-wide lease
/// for a caller `POST /v1/leases/break` refuses. Known as #3469: the test
/// fails once a write listed here leaves the lease alone, or one not
/// listed starts breaking it. Every write that reads the header is listed:
/// each one reaches the lease, because the caller's token owns the app
/// (so a release has an owner to release) and the node has deployed an
/// earlier version of it (so a rollback has somewhere to go).
const HEADER_BREAKS_A_NAMESPACE_LEASE: (ExceptionReason, &[&str]) = (
    ExceptionReason::KnownGap("#3469"),
    &[
        "scale", "env", "apply", "release", "rollback", "stop", "delete",
    ],
);

/// A Deployer scoped to one app sends each write that reads the
/// break-lease header, while somebody else holds a lease on the whole
/// namespace. Then an app-scoped token renews and releases a test lease
/// it took (#3465).
#[tokio::test]
async fn the_break_lease_header_and_a_lease_an_app_scoped_token_owns() {
    const TEAM: &str = "team-x";
    let cluster = Cluster::start("p9-break-lease").await;
    // The caller's token owns the app, so there is an owner to release, and
    // the node deployed an earlier version, so there is one to roll back to.
    let version = |image: &str| -> crate::config::app::AppSpec {
        toml::from_str(&format!(
            "image = \"{image}\"\nreplicas = 1\nnamespace = \"{TEAM}\"\nowner = \"p9-solo\""
        ))
        .unwrap()
    };
    let solo = crate::meat::AppId::new("solo", TEAM);
    cluster
        .history
        .write()
        .await
        .record(crate::meat::deploy_types::DeployHistoryEntry {
            id: crate::meat::deploy_types::DeployId(1),
            app_id: solo.clone(),
            image: "solo:0".to_string(),
            result: crate::meat::deploy_types::DeployResult::Completed,
            created_at: SystemTime::UNIX_EPOCH,
            completed_at: SystemTime::UNIX_EPOCH,
            steps_completed: 1,
            steps_total: 1,
            spec: Some(Box::new(version("solo:0"))),
        });
    let caller = cluster
        .mint_with("p9-solo", |token| {
            token.scope = TokenScope {
                apps: Some(vec!["solo".to_string()]),
                namespaces: Some(vec![TEAM.to_string()]),
            };
        })
        .await;
    let namespace_lease = serde_json::json!({
        "target": {"kind": "namespace", "namespace": TEAM}, "purpose": "promise 9",
    });
    let held = |snapshot: &Snapshot| {
        snapshot.council["agent_leases"]
            .to_string()
            .contains(&format!("namespace:{TEAM}"))
    };
    let manifest =
        format!("[app.solo]\nimage = \"solo:2\"\nnamespace = \"{TEAM}\"\nowner = \"p9-solo\"\n");
    // Delete goes last: it takes the app away.
    let writes: [(&str, String, String, bool); 7] = [
        (
            "scale",
            format!("/v1/scale/solo/{TEAM}"),
            r#"{"replicas":2}"#.to_string(),
            true,
        ),
        (
            "env",
            format!("/v1/env/solo/{TEAM}"),
            r#"{"set":{"KEY":"VALUE"},"unset":[]}"#.to_string(),
            true,
        ),
        ("apply", "/v1/apply".to_string(), manifest, false),
        (
            "release",
            format!("/v1/release/solo/{TEAM}"),
            String::new(),
            false,
        ),
        (
            "rollback",
            format!("/v1/rollback/solo/{TEAM}"),
            String::new(),
            false,
        ),
        (
            "stop",
            format!("/v1/stop/solo/{TEAM}"),
            String::new(),
            false,
        ),
        (
            "delete",
            format!("/v1/delete/solo/{TEAM}"),
            String::new(),
            false,
        ),
    ];
    let mut broke = Vec::new();
    let mut seen = Vec::new();
    for (name, path, body, json) in writes {
        // Every write starts from the same app, whatever the one before it
        // left.
        cluster
            .write(
                "the app",
                crate::council::RaftRequest::AppSpec {
                    app_id: solo.clone(),
                    spec: Box::new(version("solo:1")),
                },
            )
            .await;
        let (status, answer) = cluster
            .post("/v1/leases", &cluster.admin, namespace_lease.clone())
            .await;
        assert!(
            status.is_success(),
            "{name}: the admin takes the lease: {answer}"
        );
        assert!(held(&cluster.snapshot().await), "{name}: the lease is held");
        // The route made for breaking a lease refuses this caller.
        let (status, answer) = cluster
            .post(
                "/v1/leases/break",
                &caller,
                serde_json::json!({"target": {"kind": "namespace", "namespace": TEAM}}),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {answer}");
        assert!(
            held(&cluster.snapshot().await),
            "{name}: the break route left it"
        );
        let mut request = cluster
            .client
            .post(format!("http://{}{path}", cluster.address))
            .header("authorization", format!("Bearer {caller}"))
            .header(crate::bun::lease_fence::BREAK_LEASE_HEADER, "acknowledged")
            .body(body);
        if json {
            request = request.header("content-type", "application/json");
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        // An apply answers with its progress; the write is done when the
        // answer ends.
        let said = tokio::time::timeout(Duration::from_secs(5), response.text())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let after = cluster.snapshot().await;
        seen.push(format!(
            "{name}: {status}, lease still held: {}: {}",
            held(&after),
            said.chars()
                .take(200)
                .collect::<String>()
                .replace('\n', " ")
        ));
        if !held(&after) {
            broke.push(name);
        }
    }
    println!("promise 9 break-lease header:\n{}", seen.join("\n"));
    let (reason, listed) = HEADER_BREAKS_A_NAMESPACE_LEASE;
    assert_eq!(
        broke, listed,
        "the writes whose header broke the namespace lease aren't the ones listed ({reason:?})"
    );

    // A test lease an app-scoped token took, which #3465 allows today.
    let app_only = cluster
        .mint_with("p9-app-only-owner", |token| {
            token.scope = TokenScope {
                apps: Some(vec!["api".to_string()]),
                namespaces: None,
            };
        })
        .await;
    let (status, lease) = cluster
        .post(
            "/v1/test/leases",
            &app_only,
            serde_json::json!({"ttl_seconds": 60}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "an app-scoped token no longer takes a test lease: #3465 is out of date here: {lease}"
    );
    let id = lease["lease_id"].as_str().unwrap_or_default().to_string();
    let (renewed, answer) = cluster
        .post(
            &format!("/v1/test/leases/{id}/renew"),
            &app_only,
            serde_json::json!({"ttl_seconds": 60}),
        )
        .await;
    let (released, said) = cluster
        .send(
            &Call {
                method: reqwest::Method::DELETE,
                path: format!("/v1/test/leases/{id}"),
                body: String::new(),
                content_type: None,
                websocket: false,
            },
            &Credential::bearer(&app_only),
        )
        .await;
    println!("promise 9 owned lease: renew {renewed} {answer}; release {released} {said}");
    assert!(renewed.is_success(), "the owner renews: {answer}");
    assert!(released.is_success(), "the owner releases: {said}");
    cluster.stop().await;
}

/// What a [`Scoped::Filters`] read shows when it is asked of a node that
/// isn't the leader ([`SecondNode`]). The test works each one out from what
/// happened and fails when the table says otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Through {
    /// The node asks the leader, or every other node, with the cluster's
    /// service token, which is answered whole, and trims the answer for
    /// its own caller. The unscoped reader's answer through the node
    /// carries [`MARKER`] and a scoped caller's doesn't, and for both the
    /// leader was asked as the node.
    FiltersTheLeadersAnswer,
    /// The node passes the caller's own credential on, so the leader
    /// filters as it does when asked directly. The unscoped reader's answer
    /// carries the marker and a scoped caller's doesn't.
    LeaderFilters,
    /// The node answers from what it holds itself, which for a follower is
    /// its copy of the council's state, and asks no other node. The
    /// unscoped reader's answer carries the marker and a scoped caller's
    /// doesn't.
    FiltersWhatItHolds,
    /// The node answers from what it holds itself, and asks no other node.
    /// It holds nothing of `default`'s that the row shows, so the unscoped
    /// reader's answer carries no marker: there was nothing to filter, and
    /// nothing is known about this read through this node.
    ThisNodeOnly,
    /// The node can't answer anyone, with this status, and asks no other
    /// node. Nothing is known here either.
    Unanswered(u16),
}

/// Every [`Scoped::Filters`] row, with what it shows through the worker,
/// and the same rows again with the query that makes a node ask every other
/// node, where the row has one. The third field is that query.
const THROUGH_THE_WORKER: &[(Method, &str, &str, Through)] = &[
    (Method::Get, "/", "", Through::FiltersTheLeadersAnswer),
    (
        Method::Get,
        "/ui/node/{name}",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/ui/gitops", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/ui/fragment/apps",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/ui/fragment/batches",
        "",
        Through::ThisNodeOnly,
    ),
    (
        Method::Get,
        "/ui/fragment/summary",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/ui/fragment/alerts",
        "",
        Through::ThisNodeOnly,
    ),
    (Method::Get, "/ui/proposals", "", Through::ThisNodeOnly),
    (Method::Get, "/ui/proposal/{id}", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/status", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/status",
        "cluster=true",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/apps", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/jobs", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/jobs/definitions",
        "",
        Through::ThisNodeOnly,
    ),
    (
        Method::Get,
        "/v1/events",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/top", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/top",
        "cluster=true",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/diagnostics", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/diagnostics/apps",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/v1/diagnostics/rollouts",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/v1/cluster/summary",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/acme", "", Through::LeaderFilters),
    (
        Method::Get,
        "/v1/moves",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/rehearsals", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/gitops", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/policies/audit", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/leases", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/proposals", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/proposals/{id}", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/volumes", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/fault", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/fault",
        "cluster=true",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/resolve", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/resolve/{name}", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/routes", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/alerts", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/deploys/active", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/deploys/operations",
        "",
        Through::ThisNodeOnly,
    ),
    (Method::Get, "/v1/images", "", Through::Unanswered(503)),
    (
        Method::Get,
        "/v1/batch/summaries",
        "",
        Through::Unanswered(503),
    ),
];

/// [`THROUGH_THE_WORKER`], for a follower with a seat on the council.
const THROUGH_THE_FOLLOWER: &[(Method, &str, &str, Through)] = &[
    (Method::Get, "/", "", Through::FiltersTheLeadersAnswer),
    (
        Method::Get,
        "/ui/node/{name}",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/ui/gitops", "", Through::FiltersWhatItHolds),
    (
        Method::Get,
        "/ui/fragment/apps",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/ui/fragment/batches",
        "",
        Through::FiltersWhatItHolds,
    ),
    (
        Method::Get,
        "/ui/fragment/summary",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/ui/fragment/alerts",
        "",
        Through::ThisNodeOnly,
    ),
    (
        Method::Get,
        "/ui/proposals",
        "",
        Through::FiltersWhatItHolds,
    ),
    (
        Method::Get,
        "/ui/proposal/{id}",
        "",
        Through::FiltersWhatItHolds,
    ),
    (Method::Get, "/v1/status", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/status",
        "cluster=true",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/apps", "", Through::FiltersWhatItHolds),
    (Method::Get, "/v1/jobs", "", Through::FiltersWhatItHolds),
    (
        Method::Get,
        "/v1/jobs/definitions",
        "",
        Through::FiltersWhatItHolds,
    ),
    (
        Method::Get,
        "/v1/events",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/top", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/top",
        "cluster=true",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/diagnostics", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/diagnostics/apps",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/v1/diagnostics/rollouts",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/v1/cluster/summary",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/acme", "", Through::FiltersWhatItHolds),
    (
        Method::Get,
        "/v1/moves",
        "",
        Through::FiltersTheLeadersAnswer,
    ),
    (
        Method::Get,
        "/v1/rehearsals",
        "",
        Through::FiltersWhatItHolds,
    ),
    (Method::Get, "/v1/gitops", "", Through::FiltersWhatItHolds),
    (
        Method::Get,
        "/v1/policies/audit",
        "",
        Through::FiltersWhatItHolds,
    ),
    (Method::Get, "/v1/leases", "", Through::FiltersWhatItHolds),
    (
        Method::Get,
        "/v1/proposals",
        "",
        Through::FiltersWhatItHolds,
    ),
    (
        Method::Get,
        "/v1/proposals/{id}",
        "",
        Through::FiltersWhatItHolds,
    ),
    (Method::Get, "/v1/volumes", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/fault", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/fault",
        "cluster=true",
        Through::FiltersTheLeadersAnswer,
    ),
    (Method::Get, "/v1/resolve", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/resolve/{name}", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/routes", "", Through::ThisNodeOnly),
    (Method::Get, "/v1/alerts", "", Through::ThisNodeOnly),
    (
        Method::Get,
        "/v1/deploys/active",
        "",
        Through::FiltersWhatItHolds,
    ),
    (
        Method::Get,
        "/v1/deploys/operations",
        "",
        Through::FiltersWhatItHolds,
    ),
    (Method::Get, "/v1/images", "", Through::Unanswered(503)),
    (
        Method::Get,
        "/v1/batch/summaries",
        "",
        Through::LeaderFilters,
    ),
];

/// [`WORKER_STOPS_BEFORE_THE_SCOPE`], for a follower.
const FOLLOWER_STOPS_BEFORE_THE_SCOPE: &[(Method, &str, u16)] = &[];

/// The [`Scoped::Refuses`] rows the worker answers before it looks at the
/// caller's scope, with the status every caller gets: it can't find the
/// object, or the leader, so it never reaches the check. No answer carries
/// the marker.
const WORKER_STOPS_BEFORE_THE_SCOPE: &[(Method, &str, u16)] = &[
    (Method::Get, "/v1/batch/{id}", 503),
    (Method::Get, "/v1/batch/{id}/results", 503),
    (Method::Get, "/v1/batch/{id}/tasks/{index}/logs", 503),
    (Method::Get, "/v1/build/{id}", 404),
];

/// One request sent to a second node, and what came of it.
struct Relayed {
    status: StatusCode,
    body: String,
    whole: bool,
    /// How many requests the node sent the leader for it, with the
    /// service token and with anything else.
    asked: (u64, u64),
    /// What changed on either node.
    changed: Vec<String>,
}

/// Send `call` to `node` as `credential`, counting what the node asks the
/// leader and comparing both nodes around it. `allowed` lists what may
/// change, as for [`Snapshot::changes_since`].
async fn through(
    cluster: &Cluster,
    node: &SecondNode,
    call: &Call,
    credential: &Credential,
    allowed: &[&str],
) -> Relayed {
    let before = (cluster.snapshot().await, node.snapshot(cluster).await);
    let asked_before = node.asked.now();
    let (status, body, whole) = cluster.send_whole_to(node.address, call, credential).await;
    let asked_after = node.asked.now();
    let after = (cluster.snapshot().await, node.snapshot(cluster).await);
    let mut changed = Vec::new();
    for (name, now, then) in [
        ("the leader", &after.0, &before.0),
        (node.what, &after.1, &before.1),
    ] {
        for change in now.changes_since(then, allowed) {
            changed.push(format!("{name}: {change}"));
        }
    }
    Relayed {
        status,
        body,
        whole,
        asked: (
            asked_after.0 - asked_before.0,
            asked_after.1 - asked_before.1,
        ),
        changed,
    }
}

/// Every read any token may make, asked of a node outside the council, by
/// the unscoped reader and by the four scoped callers.
///
/// The leader is a [`Cluster`], seeded as for the other tests. The worker
/// holds nothing of `default`'s: what it knows it asks the leader for, and
/// where it asks with its own service token the leader answers whole, so
/// the worker has to filter for its caller. `GET /v1/moves` didn't, once
/// (#3461). Whatever the worker does, no answer to a scoped caller may
/// carry the marker, a row that refuses still refuses, and neither node
/// changes.
///
/// Filtering is only shown where there was something to filter: on the
/// [`THROUGH_THE_WORKER`] entries that aren't `ThisNodeOnly` or
/// `Unanswered`. The test prints how many of each there are.
#[tokio::test]
async fn a_node_outside_the_council_filters_scoped_reads_as_the_leader_does() {
    let cluster = Cluster::start("p9-worker").await;
    let worker = SecondNode::outside_the_council(&cluster).await;
    scoped_reads_through(
        cluster,
        worker,
        "THROUGH_THE_WORKER",
        THROUGH_THE_WORKER,
        WORKER_STOPS_BEFORE_THE_SCOPE,
    )
    .await;
}

/// The same reads, asked of a follower with a seat on the council. It
/// holds a copy of everything the council knows, so most reads it answers
/// itself, with the filter the leader uses. What it can't answer from its
/// copy it asks the leader for, and the batch reads it passes on with the
/// caller's own credential ([`THROUGH_THE_FOLLOWER`]).
#[tokio::test]
async fn a_follower_filters_scoped_reads_as_the_leader_does() {
    let cluster = Cluster::start_with_followers("p9-follower").await;
    let follower = SecondNode::follower(&cluster).await;
    scoped_reads_through(
        cluster,
        follower,
        "THROUGH_THE_FOLLOWER",
        THROUGH_THE_FOLLOWER,
        FOLLOWER_STOPS_BEFORE_THE_SCOPE,
    )
    .await;
}

/// Send every row of [`SCOPED_READS`] to `node`, and hold what comes back
/// to `table` and `stops`.
async fn scoped_reads_through(
    cluster: Cluster,
    node: SecondNode,
    table_name: &str,
    listed: &[(Method, &str, &str, Through)],
    stops: &[(Method, &str, u16)],
) {
    let via = node.what;
    let tag = via.trim_start_matches("the ");
    let reader = Credential::bearer(&cluster.reader);
    let mut failures = Vec::new();
    let mut requests = 0usize;
    let mut scoped_answers = 0usize;
    let mut relayed_as_the_node = 0usize;
    let mut kinds: BTreeMap<Through, usize> = BTreeMap::new();
    let mut table = Vec::new();
    let mut refused = 0usize;
    let mut stopped_first = vec![false; stops.len()];
    let mut differs: Vec<String> = Vec::new();
    let mut control_behind_a_refusal = 0usize;

    // Every row once as `call_for` builds it, and the `Filters` rows with
    // a cluster-wide query once more.
    let mut wanted: Vec<(&Route, &str, Scoped)> = Vec::new();
    for (method, path, scoped) in SCOPED_READS {
        let route = ROUTE_MATRIX
            .iter()
            .find(|route| route.method == *method && route.path == *path)
            .expect("SCOPED_READS names rows of the matrix");
        wanted.push((route, "", *scoped));
        for (_, _, query, _) in listed
            .iter()
            .filter(|(m, p, query, _)| m == method && p == path && !query.is_empty())
        {
            wanted.push((route, query, *scoped));
        }
    }
    for (method, path, query, _) in listed {
        assert!(
            scoped_read_of(*method, path) == Some(Scoped::Filters),
            "{table_name} names {method:?} {path}, which isn't a Filters row"
        );
        assert!(
            listed
                .iter()
                .filter(|(m, p, q, _)| m == method && p == path && q == query)
                .count()
                == 1,
            "{table_name} names {method:?} {path}?{query} twice"
        );
    }

    for (route, query, scoped) in wanted {
        let mut call = call_for(route, &cluster.seeded);
        if !query.is_empty() {
            let joint = if call.path.contains('?') { '&' } else { '?' };
            call.path = format!("{}{joint}{query}", call.path);
        }
        let name = format!("{} {}", row(route), query).trim_end().to_string();
        requests += 1;

        // The control: what the unscoped reader is shown through the
        // node, and whether the node asked the leader for it.
        let control = through(&cluster, &node, &call, &reader, &[]).await;
        let control_carries =
            control.whole && control.status.is_success() && control.body.contains(MARKER);
        if !control.changed.is_empty() {
            failures.push(format!(
                "{name} as the reader through {via} changed {:?}",
                control.changed
            ));
        }
        let mut scoped_asked_as_the_node = true;
        for kind in SCOPED_CALLERS {
            let credential = &cluster.credentials[&kind];
            let answer = through(&cluster, &node, &call, credential, &[]).await;
            let (at_the_leader, leaders_body, _) = cluster.send_whole(&call, credential).await;
            scoped_answers += 1;
            scoped_asked_as_the_node &= answer.asked.0 > 0;
            if answer.asked.0 > 0 {
                relayed_as_the_node += 1;
            }
            if !answer.changed.is_empty() {
                failures.push(format!(
                    "{name} as {kind:?} through {via}: {}, and it changed {:?}",
                    answer.status, answer.changed
                ));
            }
            if !answer.whole && !call.websocket {
                failures.push(format!(
                    "{name} as {kind:?} through {via}: the answer ({}) didn't end",
                    answer.status
                ));
            }
            // The check this test is for, whatever the status. The one
            // thing let through is a refusal the leader is already known
            // to word that way.
            let known_refusal = answer.status == StatusCode::FORBIDDEN
                && REFUSALS_NOT_SEARCHED.contains(&(route.method, route.path));
            if let Some(at) = answer.body.find(MARKER)
                && !known_refusal
            {
                failures.push(format!(
                    "{name} showed {kind:?} something of `default`'s through {via} ({}): ...{}",
                    answer.status,
                    answer.body[at.saturating_sub(60)..]
                        .chars()
                        .take(140)
                        .collect::<String>()
                ));
            }
            // The leader is held to the same for the cluster-wide queries,
            // which the matrix test doesn't send.
            if !query.is_empty() && leaders_body.contains(MARKER) {
                failures.push(format!(
                    "{name} showed {kind:?} something of `default`'s at the leader ({at_the_leader})"
                ));
            }
            if answer.status != at_the_leader {
                differs.push(format!(
                    "{name} as {kind:?}: {} at the leader, {} through {via}",
                    at_the_leader.as_u16(),
                    answer.status.as_u16()
                ));
            }
            if scoped == Scoped::Refuses {
                let stopped = stops
                    .iter()
                    .position(|(method, path, _)| *method == route.method && *path == route.path);
                let by_access_check = answer.status == StatusCode::FORBIDDEN
                    && (call.websocket
                        || ACCESS_REFUSALS
                            .iter()
                            .any(|message| answer.body.contains(message)));
                match stopped {
                    Some(index) if !by_access_check => {
                        stopped_first[index] = true;
                        let (_, _, status) = stops[index];
                        if answer.status.as_u16() != status || answer.status.is_success() {
                            failures.push(format!(
                                "{name} as {kind:?} through {via}: got {}, and its stops table says {status}",
                                answer.status
                            ));
                        }
                    }
                    Some(_) => {}
                    None if by_access_check => refused += 1,
                    None => failures.push(format!(
                        "{name} as {kind:?} through {via}: got {}, expected a 403 from an access check: {}",
                        answer.status,
                        answer.body.chars().take(160).collect::<String>()
                    )),
                }
            }
        }

        match scoped {
            Scoped::Filters => {
                let observed = if control_carries && control.asked.0 > 0 && scoped_asked_as_the_node
                {
                    Some(Through::FiltersTheLeadersAnswer)
                } else if control_carries && control.asked == (0, 1) {
                    Some(Through::LeaderFilters)
                } else if control_carries && control.asked == (0, 0) {
                    Some(Through::FiltersWhatItHolds)
                } else if control.asked != (0, 0) {
                    None
                } else if control.status.is_server_error() {
                    Some(Through::Unanswered(control.status.as_u16()))
                } else {
                    Some(Through::ThisNodeOnly)
                };
                let listed = listed
                    .iter()
                    .find(|(method, path, q, _)| {
                        *method == route.method && *path == route.path && *q == query
                    })
                    .map(|(_, _, _, through)| *through);
                table.push(format!(
                    "    (Method::{:?}, {:?}, {query:?}, {}),",
                    route.method,
                    route.path,
                    observed.map_or("fits no kind".to_string(), |kind| format!(
                        "Through::{kind:?}"
                    ))
                ));
                match observed {
                    Some(observed) => *kinds.entry(observed).or_default() += 1,
                    None => failures.push(format!(
                        "{name} through {via} fits no kind: the reader got {} (marker: {control_carries}), and {via} asked the leader {:?} times (as the node, as the caller)",
                        control.status, control.asked
                    )),
                }
                if observed.is_some() && listed != observed {
                    failures.push(format!(
                        "{name} through {via} is {observed:?}, and {table_name} says {listed:?}"
                    ));
                }
            }
            Scoped::Refuses if control_carries => control_behind_a_refusal += 1,
            Scoped::Refuses => {}
            // What belongs to no tenant, and what the leader has nothing
            // seeded for, shows the reader no marker through {via}
            // either.
            Scoped::NotTenantData(_) | Scoped::NotSeeded(_) => {
                if control.body.contains(MARKER) {
                    failures.push(format!(
                        "{name} is {scoped:?}, but the reader's answer through {via} carries the marker"
                    ));
                }
            }
        }
    }
    node.stop().await;
    cluster.stop().await;

    for (index, used) in stopped_first.iter().enumerate() {
        let (method, path, _) = stops[index];
        assert!(
            scoped_read_of(method, path) == Some(Scoped::Refuses) && *used,
            "{table_name}'s stops name {method:?} {path}, which isn't a Refuses row, or which {via} refuses by scope after all"
        );
    }

    println!("promise 9 {tag}: requests sent through {via} {requests}");
    println!(
        "promise 9 {tag}: answers to a scoped token searched for `default`'s marker {scoped_answers}"
    );
    println!(
        "promise 9 {tag}:   of those, {via} asked the leader with its own token for {relayed_as_the_node}"
    );
    for (kind, count) in &kinds {
        println!("promise 9 {tag}: Filters requests that are {kind:?} {count}");
    }
    println!(
        "promise 9 {tag}: Refuses rows: refusals by an access check {refused}; rows {via} answers before the scope check {}; rows where the reader is shown the marker {control_behind_a_refusal}",
        stops.len()
    );
    println!(
        "promise 9 {tag}: scoped calls whose status differs from the leader's {}:\n  {}",
        differs.len(),
        differs.join("\n  ")
    );
    if !failures.is_empty() {
        println!("{table_name} as this run saw it:\n{}", table.join("\n"));
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// `GET /v1/fault/attempts` lists the job attempts running on the node that
/// is asked, which [`Cluster`] has none of: its node has no task executor.
/// This node has one, and an attempt of a job in `default` listed on it as
/// a running task lists itself. The unscoped reader is shown the attempt,
/// and a token scoped elsewhere isn't.
#[tokio::test]
async fn a_scoped_token_is_not_shown_another_tenants_running_attempts() {
    use crate::bun::live_attempts::{AttemptHandle, LiveAttempt, LiveAttempts};
    use crate::bun::task_array_node::{NodeRunner, TaskArrayNode, TaskArrayNodeConfig};
    let cluster = Cluster::start("p9-attempts").await;
    let attempts = LiveAttempts::new();
    let _listed = attempts.register(LiveAttempt {
        namespace: NAMESPACE.to_string(),
        job: format!("{MARKER}-job"),
        batch_id: 7,
        task_count: 1,
        index: 0,
        attempt: 1,
        handle: AttemptHandle::Instance(crate::grill::InstanceId(
            "default__p9-attempt-0".to_string(),
        )),
        cgroup: None,
        shared_executor: None,
    });
    let scratch = tempfile::tempdir().unwrap();
    let runner = crate::bun::task_runtime::OwnedRunner::new(crate::grill::AnyGrill::Process(
        crate::grill::ProcessGrill::new(),
    ))
    .with_live_attempts(attempts);
    let node = TaskArrayNode::new(
        TaskArrayNodeConfig {
            root: scratch.path().join("tasks"),
            policy: Default::default(),
            default_concurrency: 1,
            backoff: (Duration::ZERO, Duration::ZERO),
            group_commit: Default::default(),
            audit_dir: None,
        },
        NodeRunner::Owned(Box::new(runner)),
    );
    let service = crate::bun::task_array_leader::TaskArrayService::with_timings(
        Some(Arc::new(node)),
        Duration::from_secs(1),
        Duration::from_secs(10),
    );
    let stop = CancellationToken::new();
    let (_agent, counted, _) = counted_agent(&stop, &scratch.path().join("volumes"));
    let app = router_with_upgrade(
        counted,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(Arc::clone(&cluster.tokens)),
        cluster.node.bearer.clone(),
        None,
        None,
        None,
        None,
        9117,
        None,
        None,
        None,
        "default".to_string(),
        Some("node-2".to_string()),
        crate::bun::build_runner::BuildSettings::with_timeout(900),
        crate::cluster::ClusterHttp::plaintext(),
        5050,
        "http",
        256 * 1024 * 1024,
        false,
        capabilities(),
        crate::bun::readiness::ReadinessTracker::new(),
        None,
        None,
        None,
        Some(Arc::new(service)),
    );
    let address = serve(app, &stop).await;
    let call = Call {
        method: reqwest::Method::GET,
        path: "/v1/fault/attempts".to_string(),
        body: String::new(),
        content_type: None,
        websocket: false,
    };
    let (status, body, whole) = cluster
        .send_whole_to(address, &call, &Credential::bearer(&cluster.reader))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        whole && body.contains(MARKER),
        "the unscoped reader is shown the attempt: {body}"
    );
    for kind in SCOPED_CALLERS {
        let (status, body, whole) = cluster
            .send_whole_to(address, &call, &cluster.credentials[&kind])
            .await;
        assert_eq!(status, StatusCode::OK, "{kind:?}: {body}");
        assert!(
            whole && !body.contains(MARKER),
            "{kind:?} was shown: {body}"
        );
    }
    stop.cancel();
    cluster.stop().await;
}

/// The rows above `AnyToken` for which a follower, asked by the row's own
/// caller, sends the leader something with the cluster's service token,
/// and what it sends. It has judged the caller itself by then, and every
/// one of these is a read. The test fails when a row joins or leaves this
/// set, when what a row sends changes, or when anything sent this way isn't
/// a `GET`: a new one has to be read before it is listed.
const FOLLOWER_ASKS_AS_ITSELF: &[(Method, &str, &[&str])] = &[
    (
        Method::Post,
        "/v1/snapshots/{namespace}/{app}",
        &["GET /v1/diagnostics/apps"],
    ),
    (
        Method::Post,
        "/v1/snapshots/{namespace}/{app}/restore",
        &["GET /v1/diagnostics/apps"],
    ),
    (
        Method::Delete,
        "/v1/snapshots/{namespace}/{app}/{name}",
        &["GET /v1/diagnostics/apps"],
    ),
    (
        Method::Delete,
        "/v1/volumes/{namespace}/{app}",
        &["GET /v1/diagnostics/apps"],
    ),
    (
        Method::Post,
        "/v1/fault",
        &["GET /v1/fault", "GET /v1/status"],
    ),
    (Method::Post, "/v1/build", &["GET /v1/capabilities"]),
    (Method::Get, "/v1/token/list", &["GET /v1/token/list"]),
];

/// The rows where a follower answers a scoped caller with a success,
/// because the thing the request names is on another node and the follower
/// holds none of its own by that name: there is nothing of the caller's to
/// act on, and it says so. The status, and the agent may be asked to look.
const FOLLOWER_FINDS_NOTHING: &[(Method, &str, u16)] = &[(Method::Delete, "/v1/fault/{id}", 200)];

/// Every row above `AnyToken`, sent to a follower by every caller it must
/// refuse.
///
/// A follower can't write, so what it is asked to change it sends to the
/// leader. Sent with the caller's own credential, the leader refuses a
/// wrong caller as it would have anyway. Sent with the follower's service
/// token, the leader would do it. So for a wrong caller the follower sends
/// nothing as itself, the answer isn't a success, and neither node changes.
///
/// Then each row's own caller sends the same request, which shows the
/// follower does pass requests on, and with whose credential.
#[tokio::test]
async fn a_follower_passes_no_wrong_callers_request_on_as_itself() {
    let cluster = Cluster::start_with_followers("p9-follower-writes").await;
    let follower = SecondNode::follower(&cluster).await;
    let rows = || {
        ROUTE_MATRIX.iter().filter(|route| {
            matches!(
                route.principal,
                RoutePrincipal::Deployer | RoutePrincipal::Admin | RoutePrincipal::System
            )
        })
    };
    let mut failures = Vec::new();
    let mut calls = 0usize;
    let mut known_gaps = 0usize;
    let mut passed_on = 0usize;
    let mut found_nothing = vec![false; FOLLOWER_FINDS_NOTHING.len()];
    let mut differs: BTreeMap<String, usize> = BTreeMap::new();
    let mut before = (cluster.snapshot().await, follower.snapshot(&cluster).await);
    for route in rows() {
        let call = call_for(route, &cluster.seeded);
        for kind in CallerKind::ALL {
            let expected = expectation(route, kind);
            let Expectation::Refused(wanted) = expected else {
                continue;
            };
            let exception = EXCEPTIONS
                .iter()
                .find(|(method, path, caller, _)| {
                    *method == route.method
                        && *path == route.path
                        && match caller {
                            Some(caller) => *caller == kind,
                            None => {
                                kind != CallerKind::ForeignCluster
                                    && expected == Expectation::Refused(StatusCode::FORBIDDEN)
                            }
                        }
                })
                .map(|(_, _, _, reason)| *reason);
            // A known gap is the matrix test's to watch, at the leader.
            if let Some(ExceptionReason::KnownGap(_)) = exception {
                known_gaps += 1;
                continue;
            }
            let asked_before = follower.asked.now();
            let (status, body, _) = cluster
                .send_whole_to(follower.address, &call, &cluster.credentials[&kind])
                .await;
            let asked = follower.asked.now();
            let after = (cluster.snapshot().await, follower.snapshot(&cluster).await);
            calls += 1;
            let name = format!("{} as {kind:?} through the follower", row(route));
            let nothing = FOLLOWER_FINDS_NOTHING
                .iter()
                .position(|(method, path, found)| {
                    *method == route.method
                        && *path == route.path
                        && *found == status.as_u16()
                        && SCOPED_CALLERS.contains(&kind)
                });
            if let Some(index) = nothing {
                found_nothing[index] = true;
            } else if status.is_success() || status == StatusCode::SWITCHING_PROTOCOLS {
                failures.push(format!("{name}: {status}, which is no refusal: {body}"));
            }
            let allowed: &[&str] = if nothing.is_some() {
                &[AGENT_COMMANDS]
            } else {
                &[]
            };
            let mut changed = after.0.changes_since(&before.0, &[]);
            changed.extend(after.1.changes_since(&before.1, allowed));
            if !changed.is_empty() {
                failures.push(format!("{name}: {status}, and it changed {changed:?}"));
            }
            if asked.0 != asked_before.0 {
                failures.push(format!(
                    "{name}: {status}, and the follower sent as itself: {:?}",
                    follower.asked.sent_as_the_node_since(asked_before.0)
                ));
            }
            if asked.1 != asked_before.1 {
                passed_on += 1;
            }
            if status != wanted && exception.is_none() && nothing.is_none() {
                *differs
                    .entry(format!(
                        "{}: {} through the follower, {} expected: {}",
                        row(route),
                        status.as_u16(),
                        wanted.as_u16(),
                        body.chars().take(80).collect::<String>().replace('\n', " ")
                    ))
                    .or_default() += 1;
            }
            before = after;
        }
    }
    // The fault the follower found nothing of is still on the leader.
    let faults = cluster.faults().await;
    if faults.iter().map(u64::to_string).collect::<Vec<_>>() != [cluster.seeded.fault.clone()] {
        failures.push(format!(
            "the seeded fault {} is no longer the one fault listed: {faults:?}",
            cluster.seeded.fault
        ));
    }
    for (index, found) in found_nothing.iter().enumerate() {
        let (method, path, _) = FOLLOWER_FINDS_NOTHING[index];
        assert!(
            *found,
            "FOLLOWER_FINDS_NOTHING names {method:?} {path}, which the follower now refuses"
        );
    }

    // The row's own caller. What it changes isn't compared: the matrix
    // test's second cluster is where a row's own caller is held to a
    // status. A node's own rows are left out, since a node's token is what
    // they take, and so is the row that moves the leadership, which would
    // make the follower the leader for the rows after it.
    let mut as_the_caller = 0usize;
    let mut as_itself = Vec::new();
    let mut answered_here = 0usize;
    for route in rows().filter(|route| {
        route.principal != RoutePrincipal::System && route.path != "/v1/cluster/elect"
    }) {
        let call = call_for(route, &cluster.seeded);
        let asked_before = follower.asked.now();
        cluster
            .send_whole_to(follower.address, &call, &rightful(&cluster, route))
            .await;
        let asked = follower.asked.now();
        match (asked.0 - asked_before.0, asked.1 - asked_before.1) {
            (0, 0) => answered_here += 1,
            (0, _) => as_the_caller += 1,
            (_, _) => {
                let mut sent = follower.asked.sent_as_the_node_since(asked_before.0);
                sent.sort();
                println!(
                    "promise 9 follower requests: {} sends as the follower itself: {sent:?}",
                    row(route)
                );
                if sent.iter().any(|request| !request.starts_with("GET ")) {
                    failures.push(format!(
                        "{} through the follower: it sent as itself something that isn't a read: {sent:?}",
                        row(route)
                    ));
                }
                as_itself.push((route.method, route.path, sent));
            }
        }
    }
    follower.stop().await;
    cluster.stop().await;

    println!("promise 9 follower requests: calls by a wrong caller {calls}");
    println!(
        "promise 9 follower requests:   of those, passed on to the leader with the caller's credential {passed_on}"
    );
    println!("promise 9 follower requests:   known gaps left to the matrix test {known_gaps}");
    println!(
        "promise 9 follower requests: refusals whose status differs from the leader's {}:",
        differs.values().sum::<usize>()
    );
    for (what, count) in &differs {
        println!("promise 9 follower requests:   {count} x {what}");
    }
    println!(
        "promise 9 follower requests: own callers: answered by the follower {answered_here}, passed on as the caller {as_the_caller}, sent as the follower itself {}",
        as_itself.len()
    );
    let listed: Vec<(Method, &str, Vec<String>)> = FOLLOWER_ASKS_AS_ITSELF
        .iter()
        .map(|(method, path, sent)| {
            (
                *method,
                *path,
                sent.iter().map(|request| request.to_string()).collect(),
            )
        })
        .collect();
    if as_itself != listed {
        failures.push(format!(
            "what a follower sends on as itself isn't what FOLLOWER_ASKS_AS_ITSELF lists: {as_itself:?}"
        ));
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
