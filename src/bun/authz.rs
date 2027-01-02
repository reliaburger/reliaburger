//! The central route → principal matrix (H4/D8 groundwork).
//!
//! Until now, every handler enforced its own role check inline, and the
//! only way to answer "who may call this route?" was to read all 4,000
//! lines of `api.rs`. That is exactly the kind of security rule that
//! drifts: add a route, forget the check, and nobody notices until a
//! review. This module lifts those decisions into one table so they can
//! be *audited in one place*.
//!
//! The table does **not** replace the per-handler checks, and it does
//! **not** add new authorisation. It records the principal each mounted
//! route requires today, and a test proves every route the router mounts
//! appears here. A new route with no matrix entry fails that test, so the
//! matrix can never silently fall behind the router.
//!
//! The *role* a route needs is only half the question; the other half is
//! **which apps** the caller's token may touch. That half lived in the
//! handlers by convention until C3 found every per-app read ignoring it,
//! so it is now a test too: see `every_per_app_route_checks_the_callers_scope`
//! below. A route pattern naming `{app}` must call `authorize_scoped`.
//!
//! There is a third question, too: what must the caller's `[permission]`
//! spec grant? Role and scope say who may read logs at all; a spec can narrow
//! a principal further, to named actions on named apps (B18). Every route that
//! reads logs or metrics, changes secrets, snapshots or builds an app, injects
//! or clears a fault, takes a test lease, or performs administration records
//! the action it needs in [`Route::permission`], and the tests below prove
//! each such handler checks it.
//!
//! The principal column is tested from the outside too:
//! `api::permission_tests::every_route_refuses_callers_below_its_principal`
//! sends every row a request as each caller ranked below it.

/// The principal class a route requires.
///
/// This is coarser than [`crate::sesame::types::ApiRole`]: it also covers routes that need *no*
/// token (`Public`), any authenticated caller regardless of role
/// (`AnyToken`), and the internal cluster node identity (`System`, the
/// service-token principal that [`crate::sesame::auth::require_system`]
/// checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutePrincipal {
    /// No token required (liveness, static assets, JWKS, join, login).
    Public,
    /// Any authenticated caller (a bearer token or a session cookie).
    AnyToken,
    /// A `Deployer` or higher (deploy, stop, chaos, submit work).
    Deployer,
    /// An `Admin` token (tokens, secrets, upgrades, elections).
    Admin,
    /// The internal system principal — a cluster node presenting the
    /// service token. Node-to-node routes only.
    System,
}

/// HTTP method a matrix entry applies to. Kept as a tiny enum rather
/// than pulling `http::Method` into a `const` context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Delete,
}

/// What a principal's `[permission]` spec must grant for a route, on top of
/// its role and token scope.
///
/// A principal with no spec is governed by role and scope alone, so these
/// gates only bite once an operator writes a `[permission.<token-name>]`
/// block. The internal system principal (node-to-node fan-out) always passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionGate {
    /// The action on the `{app}` in `{namespace}` the path names.
    App(PermissionAction),
    /// The action on every app the request body names (a manifest, or the
    /// deploy an operation id refers to).
    Body(PermissionAction),
    /// The action across the whole cluster: `apps = ["*"]` and no
    /// `namespaces` restriction. For routes that name no single app.
    Cluster(PermissionAction),
    /// The route still answers, but leaves out the rows or page sections
    /// whose app the spec doesn't grant the action for.
    Filtered(PermissionAction),
}

/// One row of the matrix: which principal a `(method, path)` needs.
#[derive(Debug, Clone, Copy)]
pub struct Route {
    pub method: Method,
    /// The axum path pattern exactly as mounted (e.g. `/v1/stop/{app}/{namespace}`).
    pub path: &'static str,
    pub principal: RoutePrincipal,
    /// The `[permission]` action the handler enforces, if any.
    pub permission: Option<PermissionGate>,
}

const fn route(method: Method, path: &'static str, principal: RoutePrincipal) -> Route {
    Route {
        method,
        path,
        principal,
        permission: None,
    }
}

/// A row whose handler also enforces a `[permission]` action.
const fn gated(
    method: Method,
    path: &'static str,
    principal: RoutePrincipal,
    gate: PermissionGate,
) -> Route {
    Route {
        method,
        path,
        principal,
        permission: Some(gate),
    }
}

use crate::config::PermissionAction;
use Method::{Delete, Get, Post};
use PermissionGate::{App, Body, Cluster, Filtered};
use RoutePrincipal::{Admin, AnyToken, Deployer, Public, System};

const ADMIN: PermissionAction = PermissionAction::Admin;
const DEPLOY: PermissionAction = PermissionAction::Deploy;
const EXEC: PermissionAction = PermissionAction::Exec;
const FAULT: PermissionAction = PermissionAction::Fault;
const LOGS: PermissionAction = PermissionAction::Logs;
const METRICS: PermissionAction = PermissionAction::Metrics;
const SCALE: PermissionAction = PermissionAction::Scale;
const SECRET_WRITE: PermissionAction = PermissionAction::SecretWrite;

/// Every route the Bun API mounts, with the principal it requires.
///
/// The order mirrors `api::router` so the two are easy to diff. When you
/// add a route to the router, add it here too — `matrix_covers_every_mounted_route`
/// fails otherwise.
pub const ROUTE_MATRIX: &[Route] = &[
    // Public — no token.
    route(Get, "/v1/health", Public),
    route(Get, "/v1/version", Public),
    route(Get, "/v1/identity/jwks", Public),
    route(Get, "/ui/static/{*path}", Public),
    route(Post, "/v1/cluster/join", Public),
    route(Get, "/v1/cluster/ca", Public),
    // No bearer token: the handler requires a member's TLS client certificate.
    route(Get, "/v1/cluster/master-key", Public),
    route(Get, "/ui/login", Public),
    route(Post, "/ui/session", Public),
    route(Post, "/ui/logout", Public),
    // Dashboard + fragments — any authenticated caller (session cookie).
    gated(Get, "/", AnyToken, Filtered(METRICS)),
    gated(
        Get,
        "/ui/app/{app}/{namespace}",
        AnyToken,
        Filtered(METRICS),
    ),
    route(Get, "/ui/node/{name}", AnyToken),
    // The GitOps page gives a scoped session what `/v1/gitops` gives a
    // scoped token: the sync's phase, and none of the repository's words.
    route(Get, "/ui/gitops", AnyToken),
    route(Get, "/ui/fragment/apps", AnyToken),
    route(Get, "/ui/fragment/batches", AnyToken),
    route(Get, "/ui/fragment/nodes", AnyToken),
    // The summary scopes itself, like `/v1/cluster/summary`.
    route(Get, "/ui/fragment/summary", AnyToken),
    gated(Get, "/ui/fragment/alerts", AnyToken, Cluster(METRICS)),
    route(
        Get,
        "/ui/fragment/app/{app}/{namespace}/instances",
        AnyToken,
    ),
    route(Get, "/ui/app/{app}/{namespace}/env", AnyToken),
    // The Proposals pages (#1682) filter by scope like `/v1/proposals`. The
    // decision forms take a browser session whose token may decide, plus
    // its anti-forgery token, and make the same checks as the API.
    route(Get, "/ui/proposals", AnyToken),
    route(Get, "/ui/proposal/{id}", AnyToken),
    gated(Post, "/ui/proposal/{id}/approve", Deployer, Body(DEPLOY)),
    gated(Post, "/ui/proposal/{id}/reject", Deployer, Body(DEPLOY)),
    gated(Post, "/ui/proposal/{id}/undo", Deployer, Body(DEPLOY)),
    // Workload lifecycle.
    gated(Post, "/v1/apply", Deployer, Body(DEPLOY)),
    route(Get, "/v1/status", AnyToken),
    route(Get, "/v1/apps", AnyToken),
    route(Get, "/v1/apps/{app}/{namespace}/spec", AnyToken),
    route(Get, "/v1/readiness", AnyToken),
    route(Get, "/v1/jobs", AnyToken),
    route(Get, "/v1/jobs/definitions", AnyToken),
    gated(Post, "/v1/jobs/runs", Deployer, Body(DEPLOY)),
    // Replay additionally requires a user principal and exact side-effect acknowledgement.
    gated(Post, "/v1/jobs/runs/{id}/replay", Deployer, Body(DEPLOY)),
    gated(
        Post,
        "/v1/jobs/definitions/{name}/{namespace}/disable",
        Deployer,
        Body(DEPLOY),
    ),
    route(Get, "/v1/events", AnyToken),
    // The audit log spans every tenant: an unscoped Admin only, never the
    // service principal (#685).
    gated(Get, "/v1/audit", Admin, Cluster(ADMIN)),
    route(Get, "/v1/ws/events", AnyToken),
    gated(Get, "/v1/ws/logs/{app}/{namespace}", AnyToken, App(LOGS)),
    route(Get, "/v1/status/{app}/{namespace}", AnyToken),
    gated(Get, "/v1/top", AnyToken, Filtered(METRICS)),
    gated(Post, "/v1/stop/{app}/{namespace}", Deployer, App(SCALE)),
    gated(Post, "/v1/delete/{app}/{namespace}", Deployer, App(DEPLOY)),
    gated(Post, "/v1/release/{app}/{namespace}", Deployer, App(DEPLOY)),
    gated(Post, "/v1/scale/{app}/{namespace}", Deployer, App(SCALE)),
    // New env means new instances: a deploy (#2858).
    gated(Post, "/v1/env/{app}/{namespace}", Deployer, App(DEPLOY)),
    gated(Get, "/v1/logs/{app}/{namespace}", AnyToken, App(LOGS)),
    gated(
        Get,
        "/v1/logs/entries/{app}/{namespace}",
        AnyToken,
        App(LOGS),
    ),
    gated(Get, "/v1/logs/query/{app}/{namespace}", AnyToken, App(LOGS)),
    gated(Post, "/v1/exec/{app}/{namespace}", Deployer, App(EXEC)),
    // A streaming exec session (#710) is checked exactly like a one-shot.
    gated(Get, "/v1/ws/exec/{app}/{namespace}", Deployer, App(EXEC)),
    // A tunnel into one instance's port is an operator's way in, like exec.
    gated(
        Get,
        "/v1/port-forward/{app}/{namespace}",
        Deployer,
        App(EXEC),
    ),
    gated(
        Get,
        "/v1/ws/port-forward/{app}/{namespace}",
        Deployer,
        App(EXEC),
    ),
    // Cluster + upgrade.
    // Renewal additionally requires the existing node TLS peer certificate.
    route(Post, "/v1/cluster/renew", System),
    // As does a trust acknowledgement (F04 R4).
    route(Post, "/v1/cluster/trust-ack", System),
    // And the security view a node with no Raft seat reads (#1477).
    route(Get, "/v1/cluster/security-view", System),
    route(Post, "/v1/cluster/workload-csr", System),
    route(Post, "/v1/registry/propose", System),
    route(Post, "/v1/registry/query", System),
    route(Get, "/v1/capabilities", AnyToken),
    route(Get, "/v1/capabilities/cluster", AnyToken),
    // Node evidence for `relish wtf`. The per-instance throttling and
    // latency are scope-filtered by the handler, on the node that answers.
    route(Get, "/v1/diagnostics", AnyToken),
    route(Get, "/v1/diagnostics/apps", AnyToken),
    route(Get, "/v1/diagnostics/rollouts", AnyToken),
    route(Post, "/v1/path", AnyToken),
    // A lease provisions isolated test namespaces or node jobs for the whole
    // cluster, so under a `[permission]` block it needs `admin` everywhere.
    gated(Post, "/v1/test/leases", Deployer, Cluster(ADMIN)),
    route(Get, "/v1/test/leases/{id}", AnyToken),
    gated(Post, "/v1/test/leases/{id}/renew", Deployer, Cluster(ADMIN)),
    gated(Delete, "/v1/test/leases/{id}", Deployer, Cluster(ADMIN)),
    route(Get, "/v1/cluster/nodes", AnyToken),
    // The summary is scoped in its handler: a scoped token sees its own
    // apps and jobs, and the cluster-wide sections come back `missing`.
    route(Get, "/v1/cluster/summary", AnyToken),
    // The shares the summary is built from, and the capacity behind it,
    // cover every tenant: the handlers refuse a scoped token.
    route(Get, "/v1/cluster/summary/node", AnyToken),
    route(Get, "/v1/cluster/summary/leader", AnyToken),
    route(Get, "/v1/cluster/capacity", AnyToken),
    // The relay only authenticates; the target node applies the forwarded
    // route's own requirement to the caller's credential.
    route(Get, "/v1/nodes/{node}/relay/{*path}", AnyToken),
    route(Post, "/v1/nodes/{node}/relay/{*path}", AnyToken),
    route(Get, "/v1/cluster/council", AnyToken),
    // Upgrades and elections act on the whole cluster: the handlers also
    // refuse a scoped Admin (`authorize_cluster_admin`).
    gated(Post, "/v1/upgrade/apply", Admin, Cluster(ADMIN)),
    route(Get, "/v1/upgrade/status", AnyToken),
    gated(Post, "/v1/upgrade/rollback", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/upgrade/start", Admin, Cluster(ADMIN)),
    route(Get, "/v1/upgrade/cluster", AnyToken),
    gated(Post, "/v1/upgrade/resume", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/upgrade/abort", Admin, Cluster(ADMIN)),
    // Setting a record a node can't read aside (#3491, #3492) lifts that
    // node's refusal of every upgrade or OS update: the whole cluster's
    // admin decides it, never a tenant's.
    gated(Post, "/v1/upgrade/marker/set-aside", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/upgrade/cluster-rollback", Admin, Cluster(ADMIN)),
    // Appliance OS updates: the leader stages on each node as the system
    // principal; operators start and steer the rollout.
    gated(Post, "/v1/os/stage", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/os/state/set-aside", Admin, Cluster(ADMIN)),
    // Boot logs (#2149): where a node sends them is no secret; changing it
    // sends the node's whole kernel log somewhere, so it acts on the cluster.
    route(Get, "/v1/os/boot-logs", AnyToken),
    gated(Post, "/v1/os/boot-logs", Admin, Cluster(ADMIN)),
    // The cluster's `[appliance]` settings (#2151): reading them tells a
    // console whether kill mode is on; changing them can turn it on.
    route(Get, "/v1/os/settings", AnyToken),
    gated(Post, "/v1/os/settings", Admin, Cluster(ADMIN)),
    route(Get, "/v1/os/rollout", AnyToken),
    gated(Post, "/v1/os/rollout/start", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/os/rollout/resume", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/os/rollout/abort", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/cluster/elect", Admin, Cluster(ADMIN)),
    // ACME (#1667): anyone may read the state (it never carries keys), a
    // scoped token its own apps' hosts only, without the account (the
    // handler filters); changing the settings is an Admin operation.
    route(Get, "/v1/acme", AnyToken),
    gated(Post, "/v1/acme/settings", Admin, Cluster(ADMIN)),
    // Failover addresses (#2109): anyone may see who holds each; moving or
    // removing one changes the cluster's front door. Renewals and releases
    // are a node's own, under its service identity.
    route(Get, "/v1/addresses", AnyToken),
    gated(Post, "/v1/addresses/move", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/addresses/{name}/delete", Admin, Cluster(ADMIN)),
    route(Post, "/v1/addresses/renew", System),
    route(Post, "/v1/addresses/release", System),
    // The resilience assessment (#631): a read, but it names every app and
    // node, so the handler refuses a namespace-scoped token.
    route(Get, "/v1/resilience", AnyToken),
    // Cold moves (#657): anyone may see them, a scoped token its own
    // apps' only, without a restore's store and archive keys (the handler
    // filters); asking for or cancelling one
    // moves a workload between nodes, an operator's call. Reports are a
    // node's own, under its service identity.
    route(Get, "/v1/moves", AnyToken),
    gated(Post, "/v1/moves", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/moves/restore", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/moves/{id}/cancel", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/moves/{id}/resolve", Admin, Cluster(ADMIN)),
    route(Post, "/v1/moves/report", System),
    route(Post, "/v1/moves/writer-leases/renew", System),
    // A source serves its frozen volume copy to the move's target only.
    route(Get, "/v1/moves/{id}/volumes", System),
    route(Get, "/v1/moves/{id}/volumes/chunk", System),
    // Recovery rehearsals (#632): anyone may read the ones their token's
    // scope covers; starting or finishing one starts or ends a copy of an
    // app, which is deploying it.
    route(Get, "/v1/rehearsals", AnyToken),
    gated(Post, "/v1/rehearsals", Deployer, Body(DEPLOY)),
    gated(Post, "/v1/rehearsals/{id}/finish", Deployer, Body(DEPLOY)),
    // Standby copies (#2114): a home takes and sends a cut only for its
    // app's standby, and the standby reports it, under node identities.
    route(Post, "/v1/standby/report", System),
    route(Post, "/v1/standby/cut", System),
    route(Get, "/v1/standby/stream", System),
    // GitOps: anyone may read the status (it never carries credentials).
    // The handler gives a scoped token the sync's state and what GitOps
    // owns in its scope, and no repository, free text or other names.
    route(Get, "/v1/gitops", AnyToken),
    gated(Post, "/v1/gitops/config", Admin, Cluster(ADMIN)),
    // Policies (#1117): anyone may read them; deleting one is an Admin
    // operation, like writing one through `relish apply`.
    route(Get, "/v1/policies", AnyToken),
    route(Get, "/v1/policies/audit", AnyToken),
    gated(Post, "/v1/policies/{name}/delete", Admin, Cluster(ADMIN)),
    // Reads only, but with a key it hands over every secret (#2108).
    gated(Post, "/v1/cluster/export", Admin, Cluster(ADMIN)),
    // Agent leases (#1686): anyone may read them, filtered by scope;
    // taking, renewing, releasing or breaking one needs `deploy` on the app,
    // or on every app in the namespace, named in the body.
    route(Get, "/v1/leases", AnyToken),
    gated(Post, "/v1/leases", Deployer, Body(DEPLOY)),
    gated(Post, "/v1/leases/renew", Deployer, Body(DEPLOY)),
    gated(Post, "/v1/leases/release", Deployer, Body(DEPLOY)),
    gated(Post, "/v1/leases/break", Deployer, Body(DEPLOY)),
    // Agent proposals (#1682): anyone may read them, filtered by scope. A
    // deployer of either kind proposes, with `deploy` (or `scale`) on every
    // app; a person who covers every touched app approves, rejects or
    // undoes; the author withdraws, which needs no `[permission]` action.
    route(Get, "/v1/proposals", AnyToken),
    gated(Post, "/v1/proposals", Deployer, Body(DEPLOY)),
    route(Get, "/v1/proposals/{id}", AnyToken),
    gated(Post, "/v1/proposals/{id}/approve", Deployer, Body(DEPLOY)),
    gated(Post, "/v1/proposals/{id}/reject", Deployer, Body(DEPLOY)),
    route(Post, "/v1/proposals/{id}/withdraw", Deployer),
    gated(Post, "/v1/proposals/{id}/undo", Deployer, Body(DEPLOY)),
    // Chaos.
    route(Post, "/v1/chaos/reserve", System),
    route(Post, "/v1/chaos/fence", System),
    route(Get, "/v1/chaos/status", AnyToken),
    // Snapshots. Reads need any token, mutations a Deployer; both are
    // additionally held to the token's app/namespace scope in the handlers,
    // and a mutation needs `deploy` on the app under a `[permission]` block.
    route(Get, "/v1/snapshots/{namespace}/{app}", AnyToken),
    gated(
        Post,
        "/v1/snapshots/{namespace}/{app}",
        Deployer,
        App(DEPLOY),
    ),
    gated(
        Post,
        "/v1/snapshots/{namespace}/{app}/restore",
        Deployer,
        App(DEPLOY),
    ),
    gated(
        Delete,
        "/v1/snapshots/{namespace}/{app}/{name}",
        Deployer,
        App(DEPLOY),
    ),
    // Managed volumes (#2121). The list is scope-filtered in the handler;
    // removing one of an app's volumes destroys its data the way a delete
    // or a restore does, so it needs what they need.
    route(Get, "/v1/volumes", AnyToken),
    // A failover by hand (#2114) moves an app's home on the operator's
    // word that the old one is off, as a move does.
    gated(Post, "/v1/volumes/failover", Admin, Cluster(ADMIN)),
    gated(
        Delete,
        "/v1/volumes/{namespace}/{app}",
        Deployer,
        App(DEPLOY),
    ),
    // Fault injection. The body (or the query, or the fault an id names)
    // says which service a fault targets; a node fault names none, so it
    // needs `fault` across the whole cluster, and the handler refuses a
    // scoped token one. The list is scope-filtered.
    gated(Post, "/v1/fault", Deployer, Body(FAULT)),
    gated(Delete, "/v1/fault", Deployer, Body(FAULT)),
    route(Get, "/v1/fault", AnyToken),
    route(Get, "/v1/fault/attempts", AnyToken),
    gated(Delete, "/v1/fault/{id}", Deployer, Body(FAULT)),
    // Discovery + routing.
    route(Post, "/v1/discovery/retire", System),
    route(Post, "/v1/discovery/withdrawn", System),
    // Discovery reads are scope-filtered: a scoped token (a workload's JWT
    // too) sees only the services and routes of its own apps.
    route(Get, "/v1/resolve", AnyToken),
    route(Get, "/v1/resolve/{name}", AnyToken),
    route(Get, "/v1/routes", AnyToken),
    // Metrics + logs + deploys.
    gated(Get, "/v1/metrics", AnyToken, Cluster(METRICS)),
    gated(Get, "/v1/metrics/summary", AnyToken, Cluster(METRICS)),
    gated(Get, "/v1/metrics/keys", AnyToken, Cluster(METRICS)),
    gated(Get, "/v1/metrics/rollup", AnyToken, Cluster(METRICS)),
    gated(Get, "/v1/metrics/rollup/owned", AnyToken, Cluster(METRICS)),
    gated(
        Get,
        "/v1/metrics/rollup/reporters",
        AnyToken,
        Cluster(METRICS),
    ),
    gated(Get, "/v1/metrics/cluster", AnyToken, Cluster(METRICS)),
    gated(
        Get,
        "/v1/metrics/app/{app}/{namespace}",
        AnyToken,
        App(METRICS),
    ),
    gated(
        Get,
        "/v1/metrics/app/{app}/{namespace}/chart",
        AnyToken,
        App(METRICS),
    ),
    gated(Get, "/v1/alerts", AnyToken, Cluster(METRICS)),
    gated(Get, "/v1/logs/sql", AnyToken, Cluster(LOGS)),
    // An export and the archive hold every tenant's logs: the handlers
    // refuse a scoped token, even an Admin one.
    gated(Post, "/v1/logs/export", Admin, Cluster(ADMIN)),
    gated(Get, "/v1/logs/archive", Admin, Cluster(ADMIN)),
    gated(Get, "/v1/logs/archive/{name}", Admin, Cluster(ADMIN)),
    route(Get, "/v1/deploys/active", AnyToken),
    route(Get, "/v1/deploys/operations", AnyToken),
    gated(
        Post,
        "/v1/deploys/operations/{id}/cancel",
        Deployer,
        Body(DEPLOY),
    ),
    route(Get, "/v1/deploys/history/{app}", AnyToken),
    gated(
        Post,
        "/v1/rollback/{app}/{namespace}",
        Deployer,
        App(DEPLOY),
    ),
    // Reconcilers poll their placements with the service token. A cluster
    // with no credentials at all (development) also answers without one.
    route(Get, "/v1/placements/{node_id}", System),
    route(Post, "/v1/test/leases/retired", System),
    // A node's reconciler reports a failed rollout to the leader (#692).
    route(Post, "/v1/rollouts/failed", System),
    gated(Post, "/v1/nodes/decommission", Admin, Cluster(ADMIN)),
    // Maintenance (#656): taking a node out of service, or putting it back,
    // changes where every tenant's work runs, so an unscoped Admin only.
    gated(Post, "/v1/nodes/{node}/cordon", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/nodes/{node}/uncordon", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/nodes/{node}/drain", Admin, Cluster(ADMIN)),
    route(Get, "/v1/nodes/{node}/drain", AnyToken),
    route(Get, "/v1/images", AnyToken),
    // Batch + build. `track`/`sign` are node-to-node (System).
    route(Post, "/v1/batch", Deployer),
    route(Get, "/v1/batch/{id}", AnyToken),
    // Task arrays. `sync` and the `local` reads are the leader's calls to
    // nodes; results and logs are also held to the array's scope.
    route(Post, "/v1/batch/array", Deployer),
    route(Post, "/v1/batch/manifest", Deployer),
    route(Get, "/v1/batch/summaries", AnyToken),
    route(Post, "/v1/batch/array/sync", System),
    route(Get, "/v1/batch/array/{id}/local/results", System),
    route(Get, "/v1/batch/array/{id}/local/tasks/{index}/logs", System),
    route(Post, "/v1/batch/{id}/cancel", Deployer),
    route(Get, "/v1/batch/{id}/results", AnyToken),
    route(Get, "/v1/batch/{id}/tasks/{index}/logs", AnyToken),
    // The destination repository names the app and namespace that need
    // `deploy`.
    gated(Post, "/v1/build", Deployer, Body(DEPLOY)),
    route(Post, "/v1/build/run", System),
    route(Post, "/v1/build/track", System),
    route(Post, "/v1/build/sign", System),
    // Scope-checked against the build's destination repository.
    route(Get, "/v1/build/{id}", AnyToken),
    // GitOps + identity + tokens + secrets. The webhook is mounted public:
    // providers sign the body, they never carry a bearer token.
    route(Post, "/v1/gitops/webhook", Public),
    // Operator-only (Admin). The service principal is refused here (AUTH4),
    // so despite being a signing route it isn't a node-to-node one.
    gated(Post, "/v1/identity/sign", Admin, Cluster(ADMIN)),
    // Credential and trust management additionally requires an unscoped user.
    gated(Post, "/v1/token/create", Admin, Cluster(ADMIN)),
    // With `local=true` the system principal may also read it: that's the
    // node fan-out asking a peer for its last-use times (F05 I2).
    gated(Get, "/v1/token/list", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/token/revoke", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/token/rotate", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/join-token/create", Admin, Cluster(ADMIN)),
    gated(Get, "/v1/join-token/list", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/join-token/revoke", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/perimeter/admit", Admin, Cluster(ADMIN)),
    route(Get, "/v1/secret/public-key", AnyToken),
    gated(Post, "/v1/secret/rotate", Admin, Cluster(SECRET_WRITE)),
    // Rotating an intermediate CA (F04 R4): the operator's root signs, so
    // only an unscoped Admin may start, submit or finalise one.
    gated(Post, "/v1/ca/rotation/prepare", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/ca/rotation/begin", Admin, Cluster(ADMIN)),
    gated(Post, "/v1/ca/rotation/finalize", Admin, Cluster(ADMIN)),
    gated(
        Post,
        "/v1/identity/signing-key/rotate",
        Admin,
        Cluster(ADMIN),
    ),
];

/// Routes that admit a node by its TLS client certificate alone, with no
/// bearer token: a node that just joined has nothing else to present. The
/// matrix lists them as `Public`, since the bearer layer lets them through.
pub const CERTIFICATE_ONLY_ROUTES: &[(Method, &str)] = &[(Get, "/v1/cluster/master-key")];

/// Whether the route `(method, path)` answers nodes only: a `System` row, or
/// one of [`CERTIFICATE_ONLY_ROUTES`]. `path` is the axum pattern. A request
/// a node forwards or relays for a person must never reach one, because it
/// arrives with the forwarding node's certificate.
pub fn is_node_only(method: &axum::http::Method, path: &str) -> bool {
    let method = match *method {
        // axum answers HEAD with the GET handler, so it is the same route.
        axum::http::Method::GET | axum::http::Method::HEAD => Get,
        axum::http::Method::POST => Post,
        axum::http::Method::DELETE => Delete,
        _ => return false,
    };
    CERTIFICATE_ONLY_ROUTES
        .iter()
        .any(|&(only_method, only_path)| only_method == method && only_path == path)
        || required_principal(method, path) == Some(RoutePrincipal::System)
}

/// Look up the principal a `(method, path)` requires, if the matrix
/// knows it. `path` is the axum pattern, not a concrete request path.
pub fn required_principal(method: Method, path: &str) -> Option<RoutePrincipal> {
    ROUTE_MATRIX
        .iter()
        .find(|r| r.method == method && r.path == path)
        .map(|r| r.principal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn required_principal_finds_known_routes() {
        assert_eq!(
            required_principal(Method::Post, "/v1/build/run"),
            Some(RoutePrincipal::System)
        );
        assert_eq!(
            required_principal(Method::Post, "/v1/apply"),
            Some(RoutePrincipal::Deployer)
        );
        assert_eq!(
            required_principal(Method::Get, "/v1/health"),
            Some(RoutePrincipal::Public)
        );
        assert_eq!(required_principal(Method::Get, "/v1/nope"), None);
    }

    #[test]
    fn matrix_has_no_duplicate_rows() {
        let mut seen = HashSet::new();
        for row in ROUTE_MATRIX {
            let method = format!("{:?}", row.method);
            assert!(
                seen.insert((method, row.path)),
                "duplicate matrix row for {} {}",
                row.path,
                row.path
            );
        }
    }

    #[test]
    fn node_to_node_routes_require_the_system_principal() {
        for path in [
            "/v1/cluster/renew",
            "/v1/cluster/trust-ack",
            "/v1/batch/array/sync",
            "/v1/build/run",
            "/v1/build/track",
            "/v1/build/sign",
        ] {
            assert_eq!(
                required_principal(Method::Post, path),
                Some(RoutePrincipal::System),
                "{path} must be a node-to-node route"
            );
        }
        assert_eq!(
            required_principal(Method::Get, "/v1/cluster/security-view"),
            Some(RoutePrincipal::System),
            "the security view must be a node-to-node route"
        );
    }

    #[test]
    fn certificate_only_and_system_routes_are_node_only() {
        let get = axum::http::Method::GET;
        let post = axum::http::Method::POST;
        assert!(is_node_only(&get, "/v1/cluster/master-key"));
        assert!(is_node_only(&post, "/v1/cluster/renew"));
        assert!(is_node_only(&get, "/v1/placements/{node_id}"));
        assert!(!is_node_only(&post, "/v1/cluster/master-key"));
        assert!(!is_node_only(&get, "/v1/status"));
        assert!(!is_node_only(&post, "/v1/exec/{app}/{namespace}"));
        assert!(!is_node_only(&get, "/v1/cluster/ca"));
    }

    /// axum serves HEAD with a route's GET handler, so HEAD on a node-only
    /// GET route is node-only too.
    #[test]
    fn head_on_a_node_only_get_route_is_node_only() {
        let head = axum::http::Method::HEAD;
        assert!(is_node_only(&head, "/v1/cluster/master-key"));
        assert!(is_node_only(&head, "/v1/placements/{node_id}"));
        assert!(!is_node_only(&head, "/v1/status"));
        assert!(!is_node_only(
            &axum::http::Method::PUT,
            "/v1/cluster/master-key"
        ));
    }

    /// A handler that reads the caller's TLS certificate trusts it to name
    /// a node, so its route must be node-only: a request forwarded for a
    /// person carries the forwarding node's certificate, not the person's.
    #[test]
    fn every_route_that_reads_the_tls_peer_is_node_only() {
        let source = include_str!("api.rs");
        let mut open = Vec::new();
        let mut checked = 0;
        for (path, handlers) in mounted_route_method_handlers(source) {
            for (method, handler) in handlers {
                let Some(body) = mounted_handler_body(source, &handler) else {
                    continue;
                };
                if !body.contains("TlsPeerCertificate") {
                    continue;
                }
                checked += 1;
                let http_method = match method {
                    Method::Get => axum::http::Method::GET,
                    Method::Post => axum::http::Method::POST,
                    Method::Delete => axum::http::Method::DELETE,
                };
                if !is_node_only(&http_method, &path) {
                    open.push(format!("{method:?} {path} → {handler}"));
                }
            }
        }
        assert!(checked >= 5, "only found {checked} TLS-peer handlers");
        assert!(
            open.is_empty(),
            "routes that trust the TLS peer but aren't node-only: {open:?}"
        );
    }

    /// Every `System` row's handler must call `require_system`, or the
    /// row is only a label. The router test in `api::permission_tests`
    /// drives most of them with real requests; this covers the ones whose
    /// internal message type it doesn't build.
    #[test]
    fn every_system_route_requires_the_system_principal() {
        let sources = [
            include_str!("api.rs"),
            include_str!("batch.rs"),
            include_str!("build_runner.rs"),
        ];
        let mut unchecked = Vec::new();
        let mut checked = 0;
        for row in ROUTE_MATRIX
            .iter()
            .filter(|row| row.principal == RoutePrincipal::System)
        {
            for source in sources {
                for (path, handlers) in mounted_route_method_handlers(source) {
                    if path != row.path {
                        continue;
                    }
                    for (method, handler) in handlers {
                        if method != row.method {
                            continue;
                        }
                        let body = mounted_handler_body(source, &handler)
                            .unwrap_or_else(|| panic!("{path} dispatches to missing {handler}"));
                        checked += 1;
                        if !body.contains("require_system") {
                            unchecked.push(format!("{path} → {handler}"));
                        }
                    }
                }
            }
        }
        assert!(checked >= 15, "only found {checked} System handlers");
        assert!(
            unchecked.is_empty(),
            "System routes whose handler never calls require_system: {unchecked:?}"
        );
    }

    #[test]
    fn route_scan_tracks_chained_methods_and_ignores_comments_and_strings() {
        let source = r#"fn routes() {
            // router.route("/comment", post(handler));
            let text = ".route(\"/string\", post(handler))";
            router.route("/v1/status", get(read).post(write))
                .route("/v1/health", axum::routing::get(health))
                .route("/v1/cluster/renew", post(renew).layer(body_limit))
                .route("/layered", get(read).route_layer(auth).post(write));
        }"#;
        assert_eq!(
            mounted_route_methods(source),
            vec![
                ("get".into(), "/v1/status".into()),
                ("post".into(), "/v1/status".into()),
                ("get".into(), "/v1/health".into()),
                ("post".into(), "/v1/cluster/renew".into()),
                ("get".into(), "/layered".into()),
                ("post".into(), "/layered".into()),
            ]
        );
        assert_eq!(required_principal(Method::Post, "/v1/status"), None);
    }

    #[test]
    fn route_scan_still_refuses_unrecognised_method_wrappers() {
        assert!(
            std::panic::catch_unwind(|| mounted_route_methods(
                r#"fn routes() { router.route("/hidden", get(read).unknown_wrapper(handler)); }"#,
            ))
            .is_err()
        );
    }

    fn mounted_route_methods(source: &str) -> Vec<(String, String)> {
        use syn::visit::Visit;
        fn methods(expression: &syn::Expr, found: &mut Vec<String>) {
            let method = match expression {
                syn::Expr::Call(call) => match call.func.as_ref() {
                    syn::Expr::Path(path) => path.path.segments.last().unwrap().ident.to_string(),
                    _ => panic!("unrecognised route method expression"),
                },
                syn::Expr::MethodCall(call) => {
                    methods(&call.receiver, found);
                    if call.method == "layer" || call.method == "route_layer" {
                        return;
                    }
                    call.method.to_string()
                }
                syn::Expr::Paren(paren) => return methods(&paren.expr, found),
                _ => panic!("route methods must be explicit in the audited router"),
            };
            assert!(
                matches!(
                    method.as_str(),
                    "get" | "post" | "delete" | "put" | "patch" | "head" | "options" | "trace"
                ),
                "unrecognised route method: {method}"
            );
            found.push(method);
        }
        #[derive(Default)]
        struct Routes(Vec<(String, String)>);
        impl<'ast> Visit<'ast> for Routes {
            fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
                syn::visit::visit_expr_method_call(self, call);
                if call.method != "route" {
                    return;
                }
                assert_eq!(call.args.len(), 2, "route must have path and method router");
                let syn::Expr::Lit(path) = &call.args[0] else {
                    panic!("route path must be literal");
                };
                let syn::Lit::Str(path) = &path.lit else {
                    panic!("route path must be a string");
                };
                let mut found = Vec::new();
                methods(&call.args[1], &mut found);
                self.0
                    .extend(found.into_iter().map(|method| (method, path.value())));
            }
        }
        let file = syn::parse_file(source).expect("router source must parse");
        let mut routes = Routes::default();
        routes.visit_file(&file);
        routes.0
    }

    /// Pair each mounted route path with the handler idents it dispatches
    /// to, by reading the `get(...)`/`post(...)`/`delete(...)` calls in the
    /// same `.route(...)` fragment.
    fn mounted_route_handlers(source: &str) -> Vec<(String, Vec<String>)> {
        mounted_route_method_handlers(source)
            .into_iter()
            .map(|(path, handlers)| {
                (
                    path,
                    handlers.into_iter().map(|(_, handler)| handler).collect(),
                )
            })
            .collect()
    }

    /// Like [`mounted_route_handlers`], with the method each handler is
    /// mounted under, so a `GET` and a `POST` on one path stay apart.
    fn mounted_route_method_handlers(source: &str) -> Vec<(String, Vec<(Method, String)>)> {
        let mut routes = Vec::new();
        for fragment in source.split(".route(").skip(1) {
            let Some(open) = fragment.find('"') else {
                continue;
            };
            let rest = &fragment[open + 1..];
            let Some(close) = rest.find('"') else {
                continue;
            };
            let path = rest[..close].to_string();
            // The fragment runs to the next `.route(`, so everything after
            // the path belongs to this route's method handlers. Only
            // `*_handler` idents count, so an unrelated `.get(` on a map in
            // the same fragment isn't mistaken for a route handler.
            let args = &rest[close..];
            let mut handlers = Vec::new();
            for (pattern, method) in [
                ("get(", Method::Get),
                ("post(", Method::Post),
                ("delete(", Method::Delete),
            ] {
                for (index, _) in args.match_indices(pattern) {
                    let ident: String = args[index + pattern.len()..]
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
                        .collect();
                    if ident.ends_with("_handler") {
                        handlers.push((method, ident));
                    }
                }
            }
            routes.push((path, handlers));
        }
        routes
    }

    /// The body of `async fn {ident}`, from its signature to the closing
    /// brace at column zero.
    fn handler_body<'a>(source: &'a str, ident: &str) -> Option<&'a str> {
        let start = source.find(&format!("async fn {ident}("))?;
        let rest = &source[start..];
        let end = rest.find("\n}\n").map(|i| i + 3).unwrap_or(rest.len());
        Some(&rest[..end])
    }

    /// api.rs mounts handlers that live in its route modules, one per
    /// route group. A handler the router names that none of these files
    /// defines fails the scans below, so a new route module must be listed.
    const API_ROUTE_MODULES: &[&str] = &[
        include_str!("api/apply.rs"),
        include_str!("api/apps.rs"),
        include_str!("api/audit.rs"),
        include_str!("api/ca.rs"),
        include_str!("api/deploys.rs"),
        include_str!("api/discovery.rs"),
        include_str!("api/env.rs"),
        include_str!("api/exec_session.rs"),
        include_str!("api/export.rs"),
        include_str!("api/faults.rs"),
        include_str!("api/acme.rs"),
        include_str!("api/addresses.rs"),
        include_str!("api/moves.rs"),
        include_str!("api/rehearsals.rs"),
        include_str!("api/standby.rs"),
        include_str!("api/drain.rs"),
        include_str!("api/gitops.rs"),
        include_str!("api/identity.rs"),
        include_str!("api/internal.rs"),
        include_str!("api/join.rs"),
        include_str!("api/leases.rs"),
        include_str!("api/proposals.rs"),
        include_str!("api/logs.rs"),
        include_str!("api/metrics.rs"),
        include_str!("api/node_info.rs"),
        include_str!("api/nodes.rs"),
        include_str!("api/os.rs"),
        include_str!("api/policies.rs"),
        include_str!("api/port_forward.rs"),
        include_str!("api/registry.rs"),
        include_str!("api/resilience.rs"),
        include_str!("api/secrets.rs"),
        include_str!("api/snapshots.rs"),
        include_str!("api/status.rs"),
        include_str!("api/test_leases.rs"),
        include_str!("api/ui.rs"),
        include_str!("api/ui_proposals.rs"),
        include_str!("api/upgrade.rs"),
        include_str!("api/volumes.rs"),
    ];

    /// A mounted handler's body, from the file that mounts it or from one
    /// of api.rs's route modules.
    fn mounted_handler_body<'a>(source: &'a str, ident: &str) -> Option<&'a str> {
        let ident = ident.strip_prefix("super::").unwrap_or(ident);
        if let Some(ident) = ident.strip_prefix("job_api::") {
            return handler_body(include_str!("job_api.rs"), ident);
        }
        if let Some(ident) = ident.strip_prefix("build_runner::") {
            return handler_body(include_str!("build_runner.rs"), ident);
        }
        if let Some(ident) = ident.strip_prefix("batch::") {
            return handler_body(include_str!("batch.rs"), ident);
        }
        if let Some(ident) = ident.strip_prefix("task_array_api::") {
            return handler_body(include_str!("task_array_api.rs"), ident);
        }
        std::iter::once(source)
            .chain(API_ROUTE_MODULES.iter().copied())
            .find_map(|candidate| handler_body(candidate, ident))
    }

    /// Any route whose path names an app must check the caller's *scope*,
    /// not just its role.
    ///
    /// This is the C3 guard. Role checks were universal from the start;
    /// scope checks were on mutations only, so every per-app read handed a
    /// scoped token another tenant's data. Enforcing it by convention is
    /// exactly what failed, so the rule is a test: name an app in a route
    /// pattern and your handler must call `authorize_scoped`.
    #[test]
    fn every_per_app_route_checks_the_callers_scope() {
        let sources = [
            include_str!("api.rs"),
            include_str!("batch.rs"),
            include_str!("build_runner.rs"),
        ];
        let mut unscoped = Vec::new();
        let mut checked = 0;
        for source in sources {
            for (path, handlers) in mounted_route_handlers(source) {
                if !path.contains("{app}") {
                    continue;
                }
                for handler in handlers {
                    let Some(body) = mounted_handler_body(source, &handler) else {
                        panic!("route {path} dispatches to {handler}, which we cannot find");
                    };
                    checked += 1;
                    if !body.contains("authorize_scoped") {
                        unscoped.push(format!("{path} → {handler}"));
                    }
                }
            }
        }
        // Guard against the scan silently matching nothing and "passing".
        assert!(
            checked >= 10,
            "only found {checked} per-app handlers — the source scan is broken, not the code"
        );
        assert!(
            unscoped.is_empty(),
            "per-app routes that never check the token's scope (C3): {unscoped:?}"
        );
    }

    fn handler_checks_permission_action(
        body: &str,
        action: PermissionAction,
        shared_auth_source: &str,
    ) -> bool {
        let marker = format!("PermissionAction::{action:?}");
        if body.contains(&marker)
            || (action == PermissionAction::Admin && body.contains("authorize_cluster_admin"))
        {
            return true;
        }
        // Only Deploy is unconditional in the one shared workload rule.
        // HostExec remains conditional and cannot satisfy another route gate.
        if action != PermissionAction::Deploy {
            return false;
        }
        let Ok(auth_file) = syn::parse_file(shared_auth_source) else {
            return false;
        };
        let Some(helper) = auth_file.items.iter().find_map(|item| match item {
            syn::Item::Fn(function) if function.sig.ident == "authorize_workload" => Some(function),
            _ => None,
        }) else {
            return false;
        };
        let shared_deploy = helper.block.stmts.iter().any(|statement| {
            let syn::Stmt::Expr(syn::Expr::Try(checked), _) = statement else {
                return false;
            };
            let syn::Expr::Call(call) = checked.expr.as_ref() else {
                return false;
            };
            let syn::Expr::Path(function) = call.func.as_ref() else {
                return false;
            };
            if !function.path.is_ident("authorize_permission") || call.args.len() != 5 {
                return false;
            }
            let Some(syn::Expr::Path(permission)) = call.args.iter().nth(1) else {
                return false;
            };
            permission
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .eq(["crate", "config", "PermissionAction", "Deploy"])
        });
        if !shared_deploy {
            return false;
        }
        let Ok(handler) = syn::parse_str::<syn::ItemFn>(body) else {
            return false;
        };
        struct SharedWorkloadGuard(bool);
        impl<'ast> syn::visit::Visit<'ast> for SharedWorkloadGuard {
            fn visit_expr_if(&mut self, expression: &'ast syn::ExprIf) {
                let recognized = (|| {
                    let syn::Expr::Let(condition) = expression.cond.as_ref() else {
                        return false;
                    };
                    let syn::Pat::TupleStruct(pattern) = condition.pat.as_ref() else {
                        return false;
                    };
                    if !pattern.path.is_ident("Err") || pattern.elems.len() != 1 {
                        return false;
                    }
                    let Some(syn::Pat::Ident(binding)) = pattern.elems.first() else {
                        return false;
                    };
                    let syn::Expr::Call(call) = condition.expr.as_ref() else {
                        return false;
                    };
                    let syn::Expr::Path(function) = call.func.as_ref() else {
                        return false;
                    };
                    if call.args.len() != 5
                        || !function
                            .path
                            .segments
                            .iter()
                            .map(|segment| segment.ident.to_string())
                            .eq(["crate", "sesame", "auth", "authorize_workload"])
                        || expression.else_branch.is_some()
                        || expression.then_branch.stmts.len() != 1
                    {
                        return false;
                    }
                    let syn::Stmt::Expr(syn::Expr::Return(returned), _) =
                        &expression.then_branch.stmts[0]
                    else {
                        return false;
                    };
                    matches!(returned.expr.as_deref(), Some(syn::Expr::Path(value)) if value.path.is_ident(&binding.ident))
                })();
                self.0 |= recognized;
                syn::visit::visit_expr_if(self, expression);
            }
        }
        let mut guard = SharedWorkloadGuard(false);
        syn::visit::Visit::visit_block(&mut guard, &handler.block);
        guard.0
    }

    #[test]
    fn permission_guardian_accepts_actual_shared_deploy_check() {
        let body = handler_body(include_str!("api/apply.rs"), "apply_handler")
            .expect("actual apply handler");
        assert!(handler_checks_permission_action(
            body,
            PermissionAction::Deploy,
            include_str!("../sesame/auth.rs"),
        ));
    }

    #[test]
    fn permission_guardian_requires_exact_error_returning_shared_call() {
        let actual = handler_body(include_str!("api/apply.rs"), "apply_handler")
            .expect("actual apply handler");
        let auth = include_str!("../sesame/auth.rs");
        for replacement in [
            "crate::sesame::auth::unrecognized_workload",
            "authorize_workload",
            "other::authorize_workload",
        ] {
            let body = actual.replace("crate::sesame::auth::authorize_workload", replacement);
            assert!(!handler_checks_permission_action(
                &body,
                PermissionAction::Deploy,
                auth
            ));
        }
        let ignored = "async fn handler() { let _ = crate::sesame::auth::authorize_workload(ctx, app, ns, host, permissions); }";
        assert!(!handler_checks_permission_action(
            ignored,
            PermissionAction::Deploy,
            auth
        ));
        assert!(!handler_checks_permission_action(
            "async fn handler() { /* crate::sesame::auth::authorize_workload(ctx, app, ns, host, permissions) */ }",
            PermissionAction::Deploy,
            auth,
        ));
        let swallowed = actual.replace("return response;", "let _ = response;");
        assert!(!handler_checks_permission_action(
            &swallowed,
            PermissionAction::Deploy,
            auth
        ));
    }

    #[test]
    fn permission_guardian_requires_real_unconditional_shared_deploy_permission() {
        let body = handler_body(include_str!("api/apply.rs"), "apply_handler")
            .expect("actual apply handler");
        for helper in [
            "pub fn authorize_workload() { Ok(()) }",
            "pub fn authorize_workload() { authorize_permission(ctx, crate::config::PermissionAction::HostExec, app, namespace, permissions)?; Ok(()) }",
            "pub fn authorize_workload() { unrelated_permission(ctx, crate::config::PermissionAction::Deploy, app, namespace, permissions)?; Ok(()) }",
            "pub fn authorize_workload() { if host { authorize_permission(ctx, crate::config::PermissionAction::Deploy, app, namespace, permissions)?; } Ok(()) }",
            "pub fn authorize_workload() { let _ = authorize_permission(ctx, crate::config::PermissionAction::Deploy, app, namespace, permissions); Ok(()) }",
            "pub fn other() { authorize_permission(ctx, crate::config::PermissionAction::Deploy, app, namespace, permissions)?; Ok(()) }",
        ] {
            assert!(!handler_checks_permission_action(
                body,
                PermissionAction::Deploy,
                helper
            ));
        }
    }

    #[test]
    fn permission_guardian_does_not_credit_optional_host_execution_or_other_actions() {
        // The actual apply handler separately checks Admin for namespace and
        // permission mutations. This isolated guard tests only the shared call.
        let body = "async fn handler() { if let Err(response) = crate::sesame::auth::authorize_workload(ctx, app, namespace, host, permissions) { return response; } }";
        for action in [
            PermissionAction::HostExec,
            PermissionAction::Exec,
            PermissionAction::Admin,
        ] {
            assert!(!handler_checks_permission_action(
                body,
                action,
                include_str!("../sesame/auth.rs"),
            ));
        }
    }

    #[test]
    fn permission_guardian_retains_direct_action_and_cluster_admin_checks() {
        assert!(handler_checks_permission_action(
            "PermissionAction::Exec",
            PermissionAction::Exec,
            "",
        ));
        assert!(handler_checks_permission_action(
            "authorize_cluster_admin",
            PermissionAction::Admin,
            "",
        ));
        assert!(!handler_checks_permission_action(
            "PermissionAction::Exec",
            PermissionAction::Deploy,
            "",
        ));
        assert!(!handler_checks_permission_action(
            "authorize_cluster_admin",
            PermissionAction::Deploy,
            "",
        ));
    }

    /// Every route the matrix gates on a `[permission]` action must name that
    /// action in its handler (B18).
    ///
    /// This is the cheap static half of the guard: it catches a new gated row
    /// whose handler forgot the check. The behavioural half, a request per
    /// route × principal, lives in `api::permission_tests`.
    #[test]
    fn every_gated_route_checks_its_permission_action() {
        let sources = [
            include_str!("api.rs"),
            include_str!("batch.rs"),
            include_str!("build_runner.rs"),
        ];
        let mut unchecked = Vec::new();
        let mut checked = 0;
        for row in ROUTE_MATRIX {
            let Some(gate) = row.permission else {
                continue;
            };
            let action = match gate {
                PermissionGate::App(action)
                | PermissionGate::Body(action)
                | PermissionGate::Cluster(action)
                | PermissionGate::Filtered(action) => action,
            };
            let marker = format!("PermissionAction::{action:?}");
            let handlers: Vec<(&str, String)> = sources
                .iter()
                .flat_map(|source| {
                    mounted_route_method_handlers(source)
                        .into_iter()
                        .filter(|(path, _)| path == row.path)
                        .flat_map(|(_, handlers)| handlers)
                        .filter(|(method, _)| *method == row.method)
                        .map(move |(_, handler)| (*source, handler))
                })
                .collect();
            assert!(!handlers.is_empty(), "no handler found for {}", row.path);
            for (source, handler) in handlers {
                let body = mounted_handler_body(source, &handler)
                    .unwrap_or_else(|| panic!("{} dispatches to missing {handler}", row.path));
                checked += 1;
                if !handler_checks_permission_action(
                    body,
                    action,
                    include_str!("../sesame/auth.rs"),
                ) {
                    unchecked.push(format!("{} → {handler} ({marker})", row.path));
                }
            }
        }
        assert!(checked >= 30, "only found {checked} gated handlers");
        assert!(
            unchecked.is_empty(),
            "gated routes whose handler never checks the permission action: {unchecked:?}"
        );
    }

    /// Events span every tenant and their routes name no app, so the
    /// per-app scan above can't see them. The listing filters each event by
    /// the caller's scope, so a controller reads its own namespace's
    /// (#1125), and it filters each node's answer before the merge
    /// (#1322); the dashboard's live stream refuses a scoped token, which
    /// it once didn't.
    #[test]
    fn both_event_routes_keep_a_scoped_token_to_its_own_events() {
        let source = include_str!("api.rs");
        let listing = mounted_handler_body(source, "events_handler").expect("events_handler");
        assert!(
            listing.contains("event_visible"),
            "events_handler must filter the live feed by scope"
        );
        assert!(
            listing.contains("cluster_recent_events(&state, &query, limit, auth.as_ref())"),
            "events_handler must hand the caller to the listing"
        );
        let merge =
            mounted_handler_body(source, "cluster_recent_events").expect("cluster_recent_events");
        assert!(
            merge.contains("event_visible(auth, event)"),
            "cluster_recent_events must filter each node's answer by scope"
        );
        let stream = mounted_handler_body(source, "ws_events_handler").expect("ws_events_handler");
        assert!(
            stream.contains("require_unscoped"),
            "ws_events_handler serves every tenant's events to a scoped token"
        );
    }

    /// F05 I1: the routes that change who can do what record who called
    /// them. A new handler for minting or revoking credentials, or for
    /// rotating keys, belongs in this list.
    #[test]
    fn trust_changing_routes_record_an_audit_event() {
        let sources = [include_str!("api.rs")];
        for handler in [
            "token_create_handler",
            "token_revoke_handler",
            "token_rotate_handler",
            "join_token_create_handler",
            "secret_rotate_handler",
        ] {
            let body = sources
                .iter()
                .find_map(|source| mounted_handler_body(source, handler))
                .unwrap_or_else(|| panic!("{handler} not found"));
            assert!(
                body.contains("record_caller_audit"),
                "{handler} changes trust without an audit event"
            );
        }
    }

    /// `/v1/logs/sql` reads across every tenant and takes no app to scope
    /// against, so it must refuse a scoped token outright.
    #[test]
    fn cluster_wide_log_sql_refuses_scoped_tokens() {
        let source = include_str!("api.rs");
        let body = mounted_handler_body(source, "logs_sql_handler").expect("logs_sql_handler");
        assert!(
            body.contains("require_unscoped"),
            "/v1/logs/sql must refuse scoped tokens — it cannot filter arbitrary SQL by tenant"
        );
    }

    /// Upgrades, rollbacks and elections change every node, so a token
    /// scoped to some apps or namespaces must not reach them.
    #[test]
    fn cluster_wide_upgrade_and_election_routes_refuse_scoped_tokens() {
        let source = include_str!("api.rs");
        for handler in [
            "upgrade_apply_handler",
            "upgrade_rollback_handler",
            "upgrade_start_handler",
            "upgrade_resume_handler",
            "upgrade_abort_handler",
            "upgrade_marker_set_aside_handler",
            "upgrade_cluster_rollback_handler",
            "cluster_elect_handler",
            "os_stage_handler",
            "os_state_set_aside_handler",
            "os_rollout_start_handler",
            "os_rollout_resume_handler",
            "os_rollout_abort_handler",
            "node_cordon_handler",
            "node_uncordon_handler",
            "node_drain_handler",
        ] {
            let body = mounted_handler_body(source, handler).expect(handler);
            assert!(
                body.contains("authorize_cluster_admin"),
                "{handler} must require an unscoped Admin"
            );
        }
    }

    /// Every route the router mounts must be present in the matrix. This
    /// is the guard that keeps the matrix honest: add a `.route(...)` and
    /// forget the matrix entry, and this fails.
    #[test]
    fn matrix_covers_every_mounted_route() {
        let matrix_routes: HashSet<(String, String)> = ROUTE_MATRIX
            .iter()
            .map(|row| {
                (
                    format!("{:?}", row.method).to_lowercase(),
                    row.path.to_string(),
                )
            })
            .collect();
        let sources = [
            include_str!("api.rs"),
            include_str!("batch.rs"),
            include_str!("build_runner.rs"),
        ];
        let mut missing = Vec::new();
        for source in sources {
            for route in mounted_route_methods(source) {
                if !matrix_routes.contains(&route) {
                    missing.push(route);
                }
            }
        }
        assert!(
            missing.is_empty(),
            "routes mounted but absent from the authz matrix: {missing:?}"
        );
    }
}
