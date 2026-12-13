//! Firewall cases: `allow_from` enforcement between apps.
//!
//! `allow_from` only opens cross-namespace paths: callers in the target's own
//! namespace are never restricted by it (`docs/manual/03_networking.md`). So
//! the callers these cases restrict run in the case's peer namespace and are
//! named as `namespace/app` (#2206), and one case pins the same-namespace rule.
//!
//! These need eBPF, both to route a VIP to a backend and to enforce the
//! policy in the connect hook, so they require [`Capability::Ebpf`] on top of
//! a container runtime and skip where it's off.
//!
//! [`Capability::Ebpf`]: crate::bun::capabilities::Capability::Ebpf

use std::collections::BTreeSet;
use std::time::Duration;

use crate::bun::capabilities::Capability;
use crate::relish::client::BunClient;
use crate::testkit::TestContext;
use crate::testkit::lease::LeaseScope;
use crate::testkit::registry::{CaseResult, TestCase, unknown};
use crate::testkit::report::TestGroup;
use crate::testkit_case;

/// An HTTP target app whose firewall allows exactly `allowed`, each written
/// as `namespace/app`.
fn target_allowing(ctx: &TestContext, app: &str, allowed: &[String]) -> String {
    let list = allowed
        .iter()
        .map(|a| format!("\"{a}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{}\n[app.{app}.firewall]\nallow_from = [{list}]\n",
        ctx.container_http_spec(app, 1),
    )
}

/// The case's peer namespace, which every case here except the
/// same-namespace one declares.
fn peer(ctx: &TestContext) -> Result<TestContext, String> {
    ctx.peer()
        .ok_or_else(|| "the case has no peer namespace".to_string())
}

/// `app` in `ctx`'s namespace, as `allow_from` names it.
fn qualified(ctx: &TestContext, app: &str) -> String {
    format!("{}/{app}", ctx.namespace)
}

/// What a probe's `wget` met, read from what it printed.
///
/// BusyBox `wget` exits 1 for every failure, so its exit status can't tell a
/// denial from a refusal. Its message can: a failed `connect()` prints
/// `wget: can't connect to remote host (VIP): <strerror>`, and the connect
/// hook (`ebpf/onion_connect.bpf.c`) picks the errno. A policy refusal
/// (`ROUTE_DENY`) fails with EPERM, "Operation not permitted". A VIP with no
/// healthy backend routed yet (`ROUTE_REFUSE`) is redirected to a closed
/// port, so it fails with ECONNREFUSED, "Connection refused" (#2570).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// `wget` fetched the page.
    Reached,
    /// EPERM: the connect hook denied the connection.
    Denied,
    /// ECONNREFUSED: the caller's node had nothing healthy to route to.
    Refused,
    /// Neither: a timeout, a reset, or output with no marker at all.
    Other,
}

impl Outcome {
    /// Classify a probe's output: `wget`'s own lines, then `REACHED` or
    /// `BLOCKED` from the probe script. The script puts the marker on its
    /// own line, but a page without a trailing newline (the test fixture's
    /// is one) would still glue an older script's marker to it, so a last
    /// line that ends in `REACHED` counts (#2910).
    fn of(output: &str) -> Self {
        let last = output.lines().map(str::trim).rfind(|line| !line.is_empty());
        if last.is_some_and(|line| line.ends_with("REACHED")) {
            Outcome::Reached
        } else if output.contains("Operation not permitted") {
            Outcome::Denied
        } else if output.contains("Connection refused") {
            Outcome::Refused
        } else {
            Outcome::Other
        }
    }

    /// The outcome in words, for a failure message.
    fn describe(self) -> &'static str {
        match self {
            Outcome::Reached => "reached",
            Outcome::Denied => "denied (EPERM: the connect hook refused it)",
            Outcome::Refused => {
                "refused (ECONNREFUSED: no healthy backend routed on the caller's node yet, \
                 not a firewall denial)"
            }
            Outcome::Other => "failed with neither EPERM nor ECONNREFUSED",
        }
    }
}

/// The outcome a probe waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Reached,
    Denied,
}

impl Expect {
    /// Whether `seen` settles the probe, pass or fail, so it stops retrying.
    ///
    /// Anything short of `Reached` may be the caller's node catching up: a
    /// refusal before the backend is routed, and a denial too, since the
    /// hook denies a namespaced caller a VIP its node doesn't know yet. A
    /// denial only counts as one with EPERM, and reaching the target settles
    /// a probe that expects a denial: it's the failure.
    fn settled_by(self, seen: Outcome) -> bool {
        match self {
            Expect::Reached => seen == Outcome::Reached,
            Expect::Denied => matches!(seen, Outcome::Denied | Outcome::Reached),
        }
    }
}

/// What one probe saw, for the verdict and for a failure message.
struct Probe {
    outcome: Outcome,
    detail: String,
}

impl Probe {
    fn reached(&self) -> bool {
        self.outcome == Outcome::Reached
    }

    /// The outcome and the raw probe, for a failure message.
    fn report(&self) -> String {
        format!("{}: {}", self.outcome.describe(), self.detail)
    }
}

/// Probe from `from_app`, in `from`'s namespace, to `vip:port` over HTTP (an
/// in-container wget) until the outcome is what `expect` wants, or settles
/// it the other way, or the case's deadline ends. The probe runs on
/// whichever node runs `from_app`.
///
/// The entry node only execs into its own instances, so sending the probe
/// there passed only while the scheduler put the caller on it (#2755).
async fn probe(
    from: &TestContext,
    from_app: &str,
    vip: &str,
    port: u16,
    expect: Expect,
) -> Result<Probe, String> {
    let (node, client) = from.node_running(from_app).await?;
    probe_until(from, &node, &client, from_app, vip, port, expect).await
}

/// One probe from `from_app`'s instance on `node`, through `client`.
async fn probe_on(
    from: &TestContext,
    node: &str,
    client: &BunClient,
    from_app: &str,
    vip: &str,
    port: u16,
) -> Result<Probe, String> {
    let script = format!(
        "wget -q -O- -T 3 http://{vip}:{port}/hostname 2>&1 && echo && echo REACHED || echo BLOCKED"
    );
    let out = from
        .exec_on_node(
            "probe",
            node,
            client,
            from_app,
            &["sh".to_string(), "-c".to_string(), script],
        )
        .await?;
    let output = out.trim().replace('\n', " ");
    Ok(Probe {
        outcome: Outcome::of(&out),
        detail: format!(
            "{}/{from_app} on {node} -> {vip}:{port}: {output}",
            from.namespace
        ),
    })
}

/// Probe from `from_app`'s instance on `node` until [`Expect::settled_by`]
/// says the outcome is final, or the case's deadline ends.
///
/// The cluster's resolve can call a backend healthy before the caller's
/// node has routed it, and one refused connect within that second failed a
/// case as "blocked by allow_from" (#2886). A changed `allow_from` takes
/// effect with the redeployed target's new instance, and the old one, with
/// the old rule, keeps the VIP healthy until the rollout replaces it: up to
/// about 40 s on the Wyse cluster. Returns the last probe, settled or not,
/// so a failure can show it.
async fn probe_until(
    from: &TestContext,
    node: &str,
    client: &BunClient,
    from_app: &str,
    vip: &str,
    port: u16,
    expect: Expect,
) -> Result<Probe, String> {
    let mut last: Option<Probe> = None;
    loop {
        let seen = match probe_on(from, node, client, from_app, vip, port).await {
            Ok(seen) => seen,
            // Near the deadline the exec itself gives up, and its error
            // alone would hide what the probes before it saw.
            Err(error) => {
                return Err(match last {
                    Some(previous) => {
                        format!("{error}; the probe before it was {}", previous.report())
                    }
                    None => error,
                });
            }
        };
        if expect.settled_by(seen.outcome) {
            return Ok(seen);
        }
        let waited = from
            .deadline
            .run("probe retry", tokio::time::sleep(PROBE_RETRY))
            .await;
        if waited.is_err() {
            return Ok(seen);
        }
        last = Some(seen);
    }
}

/// How long a probe waits before trying again.
#[cfg(not(test))]
const PROBE_RETRY: Duration = Duration::from_secs(2);
#[cfg(test)]
const PROBE_RETRY: Duration = Duration::from_millis(10);

/// Pass if `seen` is an EPERM denial. Reaching the target is the firewall's
/// failure; anything else, such as a refusal that lasted the case's
/// deadline, never tested the firewall at all, and the message says which.
fn denied(seen: &Probe, caller: &str) -> Result<(), String> {
    match seen.outcome {
        Outcome::Denied => Ok(()),
        Outcome::Reached => Err(format!(
            "{caller} reached the target despite allow_from: {}",
            seen.detail
        )),
        Outcome::Refused | Outcome::Other => Err(format!(
            "{caller} was never denied with EPERM, so the firewall wasn't tested: {}",
            seen.report()
        )),
    }
}

/// The target's VIP once it has a healthy backend. Waiting for the instance
/// to run isn't enough: on a slow node the service map lags it, and a probe
/// sent before then is refused for want of a backend, not by the firewall.
async fn healthy_vip(ctx: &TestContext, app: &str) -> Result<(String, u16), String> {
    loop {
        let last = match ctx.client.resolve(app).await {
            Ok(resolved) if !resolved.vip.is_empty() && resolved.healthy_backends > 0 => {
                return Ok((resolved.vip, resolved.port));
            }
            Ok(resolved) => format!(
                "{}/{} healthy backends",
                resolved.healthy_backends, resolved.total_backends
            ),
            Err(error) => error.to_string(),
        };
        ctx.deadline
            .run(
                "healthy backend",
                tokio::time::sleep(Duration::from_millis(500)),
            )
            .await
            .map_err(|error| format!("{app} never had a healthy backend ({last}): {error}"))?;
    }
}

/// An app listed in `allow_from` can connect to the target from another
/// namespace.
async fn allow_from_permits_listed_app(ctx: TestContext) -> Result<(), String> {
    let peer = peer(&ctx)?;
    let (target, allowed) = ("fw-target", "fw-allowed");
    ctx.apply(&target_allowing(&ctx, target, &[qualified(&peer, allowed)]))
        .await?;
    peer.apply(&peer.container_idle_spec(allowed)).await?;
    ctx.wait_running_cluster(target, 1).await?;
    peer.wait_running_cluster(allowed, 1).await?;

    let (vip, port) = healthy_vip(&ctx, target).await?;
    let seen = probe(&peer, allowed, &vip, port, Expect::Reached).await?;
    if !seen.reached() {
        return Err(format!(
            "an allowed app could not reach the target: {}",
            seen.report()
        ));
    }
    Ok(())
}

/// An app in another namespace that `allow_from` doesn't list is denied.
async fn unlisted_app_is_denied(ctx: TestContext) -> Result<(), String> {
    let peer = peer(&ctx)?;
    let (target, allowed, blocked) = ("fw-target2", "fw-ok", "fw-blocked");
    ctx.apply(&target_allowing(&ctx, target, &[qualified(&peer, allowed)]))
        .await?;
    peer.apply(&peer.container_idle_spec(blocked)).await?;
    ctx.wait_running_cluster(target, 1).await?;
    peer.wait_running_cluster(blocked, 1).await?;

    let (vip, port) = healthy_vip(&ctx, target).await?;
    let seen = probe(&peer, blocked, &vip, port, Expect::Denied).await?;
    denied(&seen, "an unlisted app")
}

/// Adding an app to `allow_from` and redeploying opens the connection,
/// once the change has reached the caller's node.
async fn firewall_reflects_allow_from_change(ctx: TestContext) -> Result<(), String> {
    let peer = peer(&ctx)?;
    let (target, first, second) = ("fw-target3", "fw-first", "fw-second");
    ctx.apply(&target_allowing(&ctx, target, &[qualified(&peer, first)]))
        .await?;
    peer.apply(&peer.container_idle_spec(second)).await?;
    ctx.wait_running_cluster(target, 1).await?;
    peer.wait_running_cluster(second, 1).await?;

    let (vip, port) = healthy_vip(&ctx, target).await?;
    // Only the target is redeployed below, so the caller stays on this node.
    let (caller_node, caller_client) = peer.node_running(second).await?;
    let before = probe_until(
        &peer,
        &caller_node,
        &caller_client,
        second,
        &vip,
        port,
        Expect::Denied,
    )
    .await?;
    denied(&before, "the second app, before being allowed,")?;
    // Now allow it and redeploy the target.
    ctx.apply(&target_allowing(
        &ctx,
        target,
        &[qualified(&peer, first), qualified(&peer, second)],
    ))
    .await?;
    ctx.wait_running_cluster(target, 1).await?;
    let (vip, port) = healthy_vip(&ctx, target).await?;
    let after = probe_until(
        &peer,
        &caller_node,
        &caller_client,
        second,
        &vip,
        port,
        Expect::Reached,
    )
    .await?;
    if !after.reached() {
        return Err(format!(
            "second app still couldn't reach the target after being added to allow_from: {}",
            after.report()
        ));
    }
    Ok(())
}

/// `allow_from` doesn't restrict callers in the target's own namespace: an
/// unlisted app there still connects.
async fn same_namespace_callers_ignore_allow_from(ctx: TestContext) -> Result<(), String> {
    let (target, listed, neighbour) = ("fw-target4", "fw-listed", "fw-neighbour");
    ctx.apply(&target_allowing(&ctx, target, &[qualified(&ctx, listed)]))
        .await?;
    ctx.apply(&ctx.container_idle_spec(neighbour)).await?;
    ctx.wait_running_cluster(target, 1).await?;
    ctx.wait_running_cluster(neighbour, 1).await?;

    let (vip, port) = healthy_vip(&ctx, target).await?;
    let seen = probe(&ctx, neighbour, &vip, port, Expect::Reached).await?;
    if !seen.reached() {
        return Err(format!(
            "an app in the target's namespace couldn't reach it: {}",
            seen.report()
        ));
    }
    Ok(())
}

/// The nodes running a `running` instance of `app` in `ctx`'s namespace.
/// A node whose status can't be read is an error, not "not hosting": the
/// instance we're looking for may be exactly there.
async fn nodes_running(
    ctx: &TestContext,
    nodes: &[(String, BunClient)],
    app: &str,
) -> Result<BTreeSet<String>, String> {
    let mut hosting = BTreeSet::new();
    for (node_id, client) in nodes {
        let statuses = client
            .status()
            .await
            .map_err(|error| format!("could not inspect node {node_id}: {error}"))?;
        if statuses
            .iter()
            .any(|i| i.app_name == app && i.namespace == ctx.namespace && i.state == "running")
        {
            hosting.insert(node_id.clone());
        }
    }
    Ok(hosting)
}

/// A node that runs every caller and none of the target, if there is one.
fn node_apart(target_on: &BTreeSet<String>, callers_on: &[&BTreeSet<String>]) -> Option<String> {
    let (first, rest) = callers_on.split_first()?;
    first
        .iter()
        .find(|node| !target_on.contains(*node) && rest.iter().all(|on| on.contains(*node)))
        .cloned()
}

/// A listed caller on another node than the target reaches it, and an
/// unlisted one there is refused. Each caller's node enforces `allow_from`,
/// so it needs the target's list from the catalogue (#2216). The other
/// cases let the scheduler pack callers beside the target, which is how
/// they missed that remote callers were refused whatever the list said.
async fn allow_from_reaches_callers_on_other_nodes(ctx: TestContext) -> CaseResult {
    let peer = peer(&ctx)?;
    let nodes = ctx.node_clients().await?;
    if nodes.len() < 2 {
        return unknown("one node can't run a caller apart from the target");
    }
    let (target, listed, unlisted) = ("fw-target5", "fw-far", "fw-stranger");
    // One replica per node, so each caller runs beside the target and
    // away from it alike: replicas of one app spread across nodes. The
    // callers serve HTTP only to publish a port: a node whose containers
    // publish none has no masquerade rule yet, and its containers can't
    // reach another node at all, firewall or not (#2219).
    let everywhere = |app: &str| peer.container_http_spec(app, nodes.len() as u32);
    ctx.apply(&target_allowing(&ctx, target, &[qualified(&peer, listed)]))
        .await?;
    peer.apply(&everywhere(listed)).await?;
    peer.apply(&everywhere(unlisted)).await?;
    ctx.wait_running_cluster(target, 1).await?;
    peer.wait_running_cluster(listed, nodes.len() as u32)
        .await?;
    peer.wait_running_cluster(unlisted, nodes.len() as u32)
        .await?;
    let (vip, port) = healthy_vip(&ctx, target).await?;

    let target_on = nodes_running(&ctx, &nodes, target).await?;
    let listed_on = nodes_running(&peer, &nodes, listed).await?;
    let unlisted_on = nodes_running(&peer, &nodes, unlisted).await?;
    let Some(apart) = node_apart(&target_on, &[&listed_on, &unlisted_on]) else {
        return Err(format!(
            "no node runs both callers apart from the target, so this can't test a remote \
             caller: {target} on {target_on:?}, {listed} on {listed_on:?}, {unlisted} on {unlisted_on:?}"
        )
        .into());
    };
    let Some((_, client)) = nodes.iter().find(|(node_id, _)| *node_id == apart) else {
        return Err(format!("node {apart} left the listing").into());
    };
    // A healthy backend on the entry node doesn't mean the caller's node
    // has it yet: its view comes with the next catalogue.
    let seen = probe_until(&peer, &apart, client, listed, &vip, port, Expect::Reached).await?;
    if !seen.reached() {
        return Err(format!(
            "a listed caller on {apart}, away from the target on {target_on:?}, couldn't reach it: {}",
            seen.report()
        )
        .into());
    }
    let seen = probe_until(&peer, &apart, client, unlisted, &vip, port, Expect::Denied).await?;
    denied(&seen, &format!("an unlisted caller on {apart}"))?;
    Ok(())
}

pub fn cases() -> Vec<TestCase> {
    vec![
        TestCase {
            name: "allow_from_permits_listed_app",
            group: TestGroup::Firewall,
            requires: &[Capability::ContainerRuntime, Capability::Ebpf],
            lease: LeaseScope::Applications,
            peer_namespace: true,
            run: testkit_case!(allow_from_permits_listed_app),
        },
        TestCase {
            name: "unlisted_app_is_denied",
            group: TestGroup::Firewall,
            requires: &[Capability::ContainerRuntime, Capability::Ebpf],
            lease: LeaseScope::Applications,
            peer_namespace: true,
            run: testkit_case!(unlisted_app_is_denied),
        },
        TestCase {
            name: "firewall_reflects_allow_from_change",
            group: TestGroup::Firewall,
            requires: &[Capability::ContainerRuntime, Capability::Ebpf],
            lease: LeaseScope::Applications,
            peer_namespace: true,
            run: testkit_case!(firewall_reflects_allow_from_change),
        },
        TestCase {
            name: "same_namespace_callers_ignore_allow_from",
            group: TestGroup::Firewall,
            requires: &[Capability::ContainerRuntime, Capability::Ebpf],
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run: testkit_case!(same_namespace_callers_ignore_allow_from),
        },
        TestCase {
            name: "allow_from_reaches_callers_on_other_nodes",
            group: TestGroup::Firewall,
            requires: &[Capability::ContainerRuntime, Capability::Ebpf],
            lease: LeaseScope::Applications,
            peer_namespace: true,
            run: testkit_case!(allow_from_reaches_callers_on_other_nodes),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firewall_targets_pass_the_validation_the_api_applies() {
        let ctx = TestContext::offline("rbtest-firewall-00");
        let peer = "rbtest-firewall-00-peer";
        for allowed in [
            vec![format!("{peer}/fw-client")],
            vec![format!("{peer}/fw-first"), format!("{peer}/fw-second")],
            vec![qualified(&ctx, "fw-listed")],
        ] {
            let spec = target_allowing(&ctx, "fw-target", &allowed);
            let config = crate::config::Config::parse(&spec).unwrap();
            if let Err(error) = config.validate_intrinsic() {
                panic!("the API would refuse this firewall target: {error}\n{spec}");
            }
        }
    }

    #[test]
    fn a_remote_caller_runs_on_a_node_without_the_target() {
        let set = |nodes: &[&str]| nodes.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
        let target = set(&["a"]);
        assert_eq!(
            node_apart(&target, &[&set(&["a", "b", "c"]), &set(&["a", "c"])]),
            Some("c".to_string())
        );
        // Packed beside the target, or split across nodes: nothing to test.
        assert_eq!(node_apart(&target, &[&set(&["a"]), &set(&["a"])]), None);
        assert_eq!(node_apart(&target, &[&set(&["b"]), &set(&["c"])]), None);
    }

    /// #2206: the cases that restrict a caller put it in another namespace,
    /// because `allow_from` ignores callers in the target's own.
    #[test]
    fn cases_that_restrict_callers_have_a_peer_namespace() {
        for case in cases() {
            let restricts = case.name != "same_namespace_callers_ignore_allow_from";
            assert_eq!(case.peer_namespace, restricts, "{}", case.name);
        }
    }

    const NAMESPACE: &str = "rbtest-firewall-06-peer";

    /// A two-node cluster as the entry node `one` shows it: `one` runs
    /// nothing and refuses an exec with Bun's own 404, and `two` runs
    /// `fw-allowed` behind `one`'s relay, where the probe reaches the target.
    /// The 0.3.6 rehearsal's third pulse placed every firewall caller this
    /// way (#2755).
    fn entry_node_without_the_caller() -> axum::Router {
        use axum::extract::Path;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::{any, get, post};
        let nodes = serde_json::json!([
            {"node_id":"one", "address":"10.0.0.1:7946", "api_address":"127.0.0.1:1",
             "state":"alive", "incarnation":1, "is_council":true, "is_leader":true, "labels":{}},
            {"node_id":"two", "address":"10.0.0.2:7946", "api_address":"127.0.0.1:1",
             "state":"alive", "incarnation":1, "is_council":true, "is_leader":false, "labels":{}}
        ]);
        let running = serde_json::json!([{
            "id": format!("{NAMESPACE}__fw-allowed-0"), "app_name": "fw-allowed",
            "namespace": NAMESPACE, "state": "running", "restart_count": 0,
            "host_port": null, "pid": 42
        }]);
        axum::Router::new()
            .route(
                "/v1/cluster/nodes",
                get(move || {
                    let nodes = nodes.clone();
                    async move { axum::Json(nodes) }
                }),
            )
            .route(
                "/v1/status",
                get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/v1/exec/{app}/{namespace}",
                post(
                    |Path((app, namespace)): Path<(String, String)>| async move {
                        let error =
                            crate::bun::no_running_instance(&app, &namespace, None, Some("one"));
                        (
                            StatusCode::NOT_FOUND,
                            axum::Json(serde_json::json!({ "error": error })),
                        )
                    },
                ),
            )
            .route(
                "/v1/nodes/{node}/relay/{*path}",
                any(move |Path((node, path)): Path<(String, String)>| {
                    let running = running.clone();
                    async move {
                        if node != "two" {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        if path == "v1/status" {
                            return axum::Json(running).into_response();
                        }
                        if path == format!("v1/exec/fw-allowed/{NAMESPACE}") {
                            return axum::Json(
                                serde_json::json!({"output": "ok\nREACHED\n", "exit_code": 0}),
                            )
                            .into_response();
                        }
                        StatusCode::NOT_FOUND.into_response()
                    }
                }),
            )
    }

    /// #2755: a probe execs on the node that runs the caller, not on the
    /// entry node, which only execs into its own instances. Sending it to
    /// the entry node passed only while the scheduler happened to put the
    /// caller there.
    #[tokio::test]
    async fn a_probe_runs_on_the_node_that_runs_the_caller() {
        use crate::testkit::context::PeerRoute;
        use crate::testkit::deadline::Deadline;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, entry_node_without_the_caller())
                .await
                .unwrap()
        });
        let ctx = TestContext {
            client: BunClient::new(&base),
            namespace: NAMESPACE.to_string(),
            lease_id: None,
            chaos_guard: Default::default(),
            capabilities: crate::bun::capabilities::ClusterCapabilities {
                node_id: "one".to_string(),
                ..Default::default()
            },
            timeout: Duration::from_secs(5),
            deadline: Deadline::after(Duration::from_secs(5)).unwrap(),
            peer_route: PeerRoute::Relay,
            trace: Default::default(),
            peer: None,
        };

        let seen = probe(&ctx, "fw-allowed", "127.128.0.9", 8080, Expect::Reached).await;
        server.abort();
        let seen = seen.unwrap();
        assert!(seen.reached(), "{}", seen.detail);
        assert!(seen.detail.contains("on two"), "{}", seen.detail);
    }

    // What the probe script prints, as BusyBox `wget` words each case: a
    // failed connect is `can't connect to remote host (VIP): <strerror>`.
    const REACHED: &str = "fw-target-0\nREACHED\n";
    const DENIED: &str = "wget: can't connect to remote host (127.128.0.9): \
                          Operation not permitted\nBLOCKED\n";
    const REFUSED: &str = "wget: can't connect to remote host (127.128.0.9): \
                           Connection refused\nBLOCKED\n";
    const TIMED_OUT: &str = "wget: download timed out\nBLOCKED\n";

    #[test]
    fn a_probe_tells_a_denial_from_a_refusal() {
        assert_eq!(Outcome::of(REACHED), Outcome::Reached);
        assert_eq!(Outcome::of(DENIED), Outcome::Denied);
        assert_eq!(Outcome::of(REFUSED), Outcome::Refused);
        assert_eq!(Outcome::of(TIMED_OUT), Outcome::Other);
        assert_eq!(Outcome::of(""), Outcome::Other);
        // Only the script's last line says the fetch worked.
        assert_eq!(Outcome::of("REACHED\nBLOCKED\n"), Outcome::Other);
    }

    /// #2910: the fixture's page has no trailing newline, so the marker
    /// can share its line. What the probe printed against the real page
    /// counts as reached, both as the script now prints it and as it did.
    #[test]
    fn a_probe_of_the_real_fixture_page_reads_as_reached() {
        use crate::testkit::context::HTTP_PAGE;
        assert!(
            !HTTP_PAGE.ends_with('\n'),
            "the page gained a newline: {HTTP_PAGE:?}"
        );
        assert_eq!(
            Outcome::of(&format!("{HTTP_PAGE}\nREACHED\n")),
            Outcome::Reached
        );
        assert_eq!(
            Outcome::of(&format!("{HTTP_PAGE}REACHED\n")),
            Outcome::Reached
        );
        assert_eq!(
            Outcome::of(&format!("{HTTP_PAGE}\nBLOCKED\n")),
            Outcome::Other
        );
    }

    /// #2886: a refusal is the caller's node not routing the backend yet,
    /// not a firewall verdict, so it settles neither kind of probe.
    #[test]
    fn only_a_reach_or_an_eperm_settles_a_probe() {
        use Outcome::*;
        for (expect, settled) in [
            (Expect::Reached, vec![Reached]),
            (Expect::Denied, vec![Denied, Reached]),
        ] {
            for seen in [Reached, Denied, Refused, Other] {
                assert_eq!(
                    expect.settled_by(seen),
                    settled.contains(&seen),
                    "{expect:?} after {seen:?}"
                );
            }
        }
    }

    #[test]
    fn a_failure_names_what_the_probe_saw() {
        let refused = Probe {
            outcome: Outcome::of(REFUSED),
            detail: "ns/caller on one -> vip".to_string(),
        };
        assert!(
            refused.report().contains("ECONNREFUSED"),
            "{}",
            refused.report()
        );
        assert!(refused.report().contains("not a firewall denial"));
        let error = denied(&refused, "an unlisted app").unwrap_err();
        assert!(error.contains("never denied with EPERM"), "{error}");
        let reached = Probe {
            outcome: Outcome::Reached,
            detail: String::new(),
        };
        let error = denied(&reached, "an unlisted app").unwrap_err();
        assert!(error.contains("despite allow_from"), "{error}");
        let eperm = Probe {
            outcome: Outcome::of(DENIED),
            detail: String::new(),
        };
        assert!(eperm.report().contains("EPERM"));
        assert!(denied(&eperm, "an unlisted app").is_ok());
    }

    /// One node, `one`, that answers each exec into `fw-caller` with the
    /// next of `outputs`, repeating the last.
    async fn node_answering(
        outputs: &[&str],
        deadline: Duration,
    ) -> (TestContext, tokio::task::JoinHandle<()>) {
        use crate::testkit::context::PeerRoute;
        use crate::testkit::deadline::Deadline;
        use axum::routing::post;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        let outputs = Arc::new(Mutex::new(
            outputs
                .iter()
                .map(|o| o.to_string())
                .collect::<VecDeque<_>>(),
        ));
        let router = axum::Router::new().route(
            "/v1/exec/{app}/{namespace}",
            post(move || {
                let outputs = outputs.clone();
                async move {
                    let mut outputs = outputs.lock().unwrap();
                    let output = if outputs.len() > 1 {
                        outputs.pop_front().unwrap()
                    } else {
                        outputs[0].clone()
                    };
                    axum::Json(serde_json::json!({"output": output, "exit_code": 0}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let ctx = TestContext {
            client: BunClient::new(&base),
            namespace: NAMESPACE.to_string(),
            lease_id: None,
            chaos_guard: Default::default(),
            capabilities: crate::bun::capabilities::ClusterCapabilities {
                node_id: "one".to_string(),
                ..Default::default()
            },
            timeout: deadline,
            deadline: Deadline::after(deadline).unwrap(),
            peer_route: PeerRoute::Relay,
            trace: Default::default(),
            peer: None,
        };
        (ctx, server)
    }

    async fn probe_node(
        outputs: &[&str],
        deadline: Duration,
        expect: Expect,
    ) -> Result<Probe, String> {
        let (ctx, server) = node_answering(outputs, deadline).await;
        let client = ctx.client.clone();
        let seen = probe_until(
            &ctx,
            "one",
            &client,
            "fw-caller",
            "127.128.0.9",
            8080,
            expect,
        )
        .await;
        server.abort();
        seen
    }

    /// #2886: the soak's same-namespace probe was refused 0.6 s after the
    /// cluster called the target healthy, and one try failed the case.
    #[tokio::test]
    async fn a_probe_expecting_a_reach_retries_a_refusal() {
        let seen = probe_node(
            &[REFUSED, REFUSED, REACHED],
            Duration::from_secs(5),
            Expect::Reached,
        )
        .await
        .unwrap();
        assert!(seen.reached(), "{}", seen.report());
    }

    #[tokio::test]
    async fn a_probe_expecting_a_denial_waits_past_a_refusal_for_eperm() {
        let seen = probe_node(&[REFUSED, DENIED], Duration::from_secs(5), Expect::Denied)
            .await
            .unwrap();
        assert_eq!(seen.outcome, Outcome::Denied, "{}", seen.report());
    }

    #[tokio::test]
    async fn a_probe_expecting_a_denial_stops_at_a_reach() {
        let seen = probe_node(&[REACHED, DENIED], Duration::from_secs(5), Expect::Denied)
            .await
            .unwrap();
        assert!(seen.reached(), "{}", seen.report());
    }

    #[tokio::test]
    async fn a_refusal_that_outlasts_the_deadline_is_reported_as_one() {
        let seen = probe_node(&[REFUSED], Duration::from_millis(1500), Expect::Reached).await;
        // The last retry's exec may run out of deadline itself, so the
        // refusal comes back either as the probe or inside the error.
        let said = match seen {
            Ok(seen) => {
                assert_eq!(seen.outcome, Outcome::Refused);
                seen.report()
            }
            Err(error) => error,
        };
        assert!(said.contains("ECONNREFUSED"), "{said}");
    }
}
