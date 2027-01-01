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
    const ALL: [CallerKind; 13] = [
        CallerKind::NoToken,
        CallerKind::Nonsense,
        CallerKind::NeverIssued,
        CallerKind::Expired,
        CallerKind::Revoked,
        CallerKind::RotatedOut,
        CallerKind::OtherNamespace,
        CallerKind::TooLowRole,
        CallerKind::ReadOnly,
        CallerKind::Agent,
        CallerKind::NodeCertificateAlone,
        CallerKind::UserTokenOnNodeRoute,
        CallerKind::ForeignCluster,
    ];
}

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
        OtherNamespace if HIDDEN_FROM_OTHER_NAMESPACES.contains(&(route.method, route.path)) => {
            Refused(StatusCode::NOT_FOUND)
        }
        OtherNamespace if changes || node_only => forbidden,
        OtherNamespace => Answers,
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
    /// The object the row acts on can't be made in this harness, so every
    /// caller with the role gets the same 404, whatever its scope.
    NoSuchObject,
    /// Not called at all.
    SeeTheMaintainer,
}

/// The combinations whose status can't be asserted, each with its reason.
/// `None` for the caller means every caller the row's handler would
/// otherwise refuse with a 403. An entry for a row the matrix no longer has, or one
/// that is never used, fails the test.
const EXCEPTIONS: &[(Method, &str, Option<CallerKind>, ExceptionReason)] = &[
    (
        Method::Post,
        "/v1/discovery/retire",
        None,
        ExceptionReason::NodeMessageNotBuilt,
    ),
    (
        Method::Post,
        "/v1/jobs/runs/{id}/replay",
        Some(CallerKind::OtherNamespace),
        ExceptionReason::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/deploys/operations/{id}/cancel",
        Some(CallerKind::OtherNamespace),
        ExceptionReason::NoSuchObject,
    ),
    (
        Method::Post,
        "/v1/logs/export",
        Some(CallerKind::OtherNamespace),
        ExceptionReason::SeeTheMaintainer,
    ),
    (
        Method::Delete,
        "/v1/fault/{id}",
        Some(CallerKind::OtherNamespace),
        ExceptionReason::SeeTheMaintainer,
    ),
];

/// The ids of the objects [`Cluster::start`] makes, for the rows that name
/// one.
#[derive(Debug, Clone)]
struct Seeded {
    proposal: String,
    batch: String,
    test_lease: String,
}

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
        "/v1/jobs/runs/{id}/replay" => {
            json!({"acknowledged": true, "node": "node-1", "grant_digest": "none"})
        }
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
    let id = if route.path.contains("/proposal") {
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
        .replace("{name}", "nightly")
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
    let (body, content_type) = body_for(route).unwrap_or_default();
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
    _logs: tempfile::TempDir,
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
        let (council, _log, init) = super::tests::seeded_council_with_init(tag).await;
        let foreign = crate::sesame::init::initialize_cluster("elsewhere", "node-1").unwrap();
        let service_token =
            crate::sesame::token::derive_service_token(&init.master_secret).unwrap();
        let foreign_service_token =
            crate::sesame::token::derive_service_token(&foreign.master_secret).unwrap();

        for app in ["api", "web", "spare"] {
            let spec: crate::config::app::AppSpec =
                toml::from_str(&format!("image = \"{app}:1\"\nreplicas = 1")).unwrap();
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

        // A real agent on the mock runtime, behind a counter: every
        // command the API sends it is counted on the way.
        let stop = CancellationToken::new();
        let (agent_tx, agent_rx) = mpsc::channel(64);
        let mut bun = BunAgent::new(
            MockGrill::new(),
            PortAllocator::new(30000, 31000),
            agent_rx,
            stop.clone(),
        );
        tokio::spawn(async move { bun.run().await });
        let config = crate::config::Config::parse(
            "[app.api]\nimage = \"api:1\"\n\n[app.web]\nimage = \"web:1\"\n\n\
             [app.spare]\nimage = \"spare:1\"\n",
        )
        .unwrap();
        let (events, mut progress) = mpsc::channel(64);
        agent_tx
            .send(AgentCommand::Deploy { config, events })
            .await
            .unwrap();
        while progress.recv().await.is_some() {}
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

        let logs = tempfile::tempdir().unwrap();
        let log_store = crate::ketchup::log_store::LogStore::new(logs.path().to_path_buf());
        let app = router_with_upgrade(
            counted_tx,
            None,
            Some(Arc::new(RwLock::new(log_store))),
            Some(Arc::new(RwLock::new(
                crate::bun::agent::DeployHistory::default(),
            ))),
            None,
            None,
            Some(Arc::clone(&council)),
            Some(Arc::clone(&tokens)),
            Some(service_token.clone()),
            None,
            None,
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
            capabilities(),
            crate::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            None,
            None,
        );
        // The connection layer's part: the certificate the client showed
        // in the TLS handshake, as a request extension.
        let home_certificate = init.node_certificate.certificate_der.clone();
        let foreign_certificate = foreign.node_certificate.certificate_der.clone();
        let app = app.layer(axum::middleware::from_fn(
            move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                let certificate = match request
                    .headers()
                    .get(PEER_HEADER)
                    .and_then(|value| value.to_str().ok())
                {
                    Some(HOME_PEER) => Some(home_certificate.clone()),
                    Some(FOREIGN_PEER) => Some(foreign_certificate.clone()),
                    _ => None,
                };
                if let Some(certificate) = certificate {
                    request
                        .extensions_mut()
                        .insert(TlsPeerCertificate(certificate.into()));
                }
                next.run(request)
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = stop.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { serving.cancelled().await })
                .await
                .unwrap();
        });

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
            seeded: Seeded {
                proposal: "7".to_string(),
                batch: "7".to_string(),
                test_lease: "7".to_string(),
            },
            _logs: logs,
            address,
            council,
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
                        "reason": "seeded for promise 9",
                    }),
                    "id",
                )
                .await,
            batch: cluster
                .seed(
                    "/v1/batch/array",
                    &deployer,
                    serde_json::json!({
                        "name": "seeded", "namespace": NAMESPACE,
                        "template": {"image": "report:latest", "command": ["true"]},
                        "spec": {"count": 1},
                    }),
                    "batch_id",
                )
                .await,
            test_lease: cluster
                .seed(
                    "/v1/test/leases",
                    &deployer,
                    serde_json::json!({"ttl_seconds": 60}),
                    "lease_id",
                )
                .await,
        };
        cluster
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
        if call.websocket {
            return (self.websocket_status(call, credential).await, String::new());
        }
        let mut request = self
            .client
            .request(
                call.method.clone(),
                format!("http://{}{}", self.address, call.path),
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
            .and_then(Result::ok)
            .unwrap_or_default();
        (status, body)
    }

    /// `WebSocketUpgrade` rejects a request that isn't a real handshake
    /// before the handler runs, so a WebSocket row needs an actual client.
    async fn websocket_status(&self, call: &Call, credential: &Credential) -> StatusCode {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://{}{}", self.address, call.path)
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
        let council = serde_json::to_value(self.council.desired_state().await)
            .expect("the council's state serialises");
        let tokens = self.tokens.read().await.clone();
        let (response, reply) = oneshot::channel();
        self.agent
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
            agent_commands: self.agent_commands.load(Ordering::SeqCst),
        }
    }

    async fn stop(self) {
        self.stop.cancel();
        self.council.shutdown().await.unwrap();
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
        "/v1/jobs/runs/{id}/replay",
        404,
        Stop::NoSuchObject,
    ),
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
    (Method::Post, "/v1/addresses/move", 409, Stop::NoSuchObject),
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
    (Method::Get, "/v1/resolve/{name}", 404, Stop::NoSuchObject),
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
        "/v1/deploys/operations/{id}/cancel",
        404,
        Stop::NoSuchObject,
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
    (Method::Get, "/v1/build/{id}", 404, Stop::NoSuchObject),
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
    let mut not_called = 0usize;
    let mut not_applicable = 0usize;
    let mut excepted: BTreeMap<ExceptionReason, usize> = BTreeMap::new();
    let mut used_exceptions = vec![false; EXCEPTIONS.len()];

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
            if let Some(index) = exception
                && EXCEPTIONS[index].3 == ExceptionReason::SeeTheMaintainer
            {
                used_exceptions[index] = true;
                not_called += 1;
                continue;
            }
            let (status, body) = cluster.send(&call, &cluster.credentials[&kind]).await;
            let after = cluster.snapshot().await;
            *ran.entry(kind).or_default() += 1;
            let allowed: &[&str] = match expected {
                Expectation::MayPropose => &["proposals", "agent_leases", "last_applied_log"],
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
                // An exception that is refused after all is out of date.
                if expected == Expectation::Refused(status) {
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
        }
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
    for (method, path) in AGENT_MAY_CALL.iter().chain(HIDDEN_FROM_OTHER_NAMESPACES) {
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
    println!("promise 9: combinations not called (exceptions) {not_called}");
    println!("promise 9: combinations that don't exist {not_applicable}");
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
