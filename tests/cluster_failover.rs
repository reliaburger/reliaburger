//! Phase 12b.2 tier acceptance: an 8+ node cluster reconciles and reports
//! through leader failover (H1/D1, CP1, CP5).
//!
//! Nine fully wired in-process nodes (gossip + Raft + reporting + a real
//! BunAgent on ProcessGrill + HTTP API + leader scheduler + placement
//! reconciler — the exact `bun --cluster` wiring). The council caps at
//! seven voters, so two nodes are genuine workers with no Raft view of the
//! leader: everything they know arrives through the gossip directory. The
//! test proves that (a) every node — voter or worker — reports to the
//! leader, (b) a daemonset app converges onto the workers, and (c) killing
//! the leader re-points every survivor at the new leader, whose aggregator
//! recovers full coverage in a fresh epoch and still reconciles placements.
//!
//! Every test is hermetic (#721): a [`Fixture`] gives it a fresh data
//! directory and leased port blocks, and the tests ask the cluster which
//! node leads instead of assuming the bootstrap node still does.
//!
//! Gated behind `RELIABURGER_CLUSTER_TESTS=1` (the
//! `RELIABURGER_UPGRADE_TESTS` precedent): nine nodes with seven-voter Raft
//! elections are far past a 2-core CI budget. Run via
//! `RELIABURGER_CLUSTER_TESTS=1 cargo test --test cluster_failover`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use reliaburger::cluster::orchestrate::spawn_placement_reconciler;
use reliaburger::council::types::RaftRequest;
use reliaburger::council::{CouncilError, CouncilResponse};
use reliaburger::meat::{AppId, NodeId};
use reliaburger::reporting::aggregator::AggregatedState;

#[path = "support/bun_process.rs"]
mod bun_process;
#[path = "support/cluster.rs"]
mod cluster_support;
use bun_process::{PortBlockReservation, reserve_port_block_lease};
use cluster_support::{
    MembershipSource, WiredNode, WiredNodeOptions, clear_fixture_dir, cluster_tests_enabled,
    is_port_taken, local, try_start_wired_node,
};

const RETIREMENT_SERVICE_TOKEN: &str = "cluster-test-retirement-service";
const NODE_COUNT: usize = 9;
/// Gossip, Raft, reporting and API: `start_wired_node`'s port block.
const PORTS_PER_NODE: u16 = 4;

impl WiredNode {
    /// Resolve a service by name against this node's agent — the merged
    /// local + cluster-catalogue view (12b.4).
    async fn resolve(&self, app: &str) -> Option<reliaburger::onion::types::ResolveResponse> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(reliaburger::bun::agent::AgentCommand::Resolve {
                app_name: app.to_string(),
                response: tx,
            })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    /// The ingress routes this node's Wrapper would serve.
    async fn routes(&self) -> Vec<reliaburger::wrapper::types::RouteInfo> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .cmd_tx
            .send(reliaburger::bun::agent::AgentCommand::Routes { response: tx })
            .await
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    async fn is_leader(&self) -> bool {
        self.council.is_leader().await
    }

    fn voter_count(&self) -> usize {
        self.metrics_rx
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .count()
    }

    fn voter_ids(&self) -> BTreeSet<u64> {
        self.metrics_rx
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect()
    }
}

/// One test's cluster resources, shared with nothing else.
///
/// Each node keeps its data under the fixture's own temporary directory and
/// binds a port block leased from the range the other suites lease from, so
/// a parallel suite can't hold one of its ports and an earlier run can't
/// leave state where this one looks (#721).
struct Fixture {
    /// Cancelling this kills every node; each node also has a child token.
    root: CancellationToken,
    data: tempfile::TempDir,
    /// Leased port blocks by node index, held until the test ends so a
    /// killed node's ports stay ours.
    ports: BTreeMap<usize, PortBlockReservation>,
    /// Nodes whose ports are fixed: the test has read one of them, or the
    /// node has started. A node outside this set that can't bind its block
    /// gets a fresh one (#2597); one inside it keeps its block.
    fixed: BTreeSet<usize>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: CancellationToken::new(),
            data: tempfile::Builder::new()
                .prefix("rb-failover-")
                .tempdir()
                .unwrap(),
            ports: BTreeMap::new(),
            fixed: BTreeSet::new(),
        }
    }

    /// The first (gossip) port of node `index`'s block, leased on first use.
    /// From here on the node keeps that block: the test may hand it out.
    fn gossip_port(&mut self, index: usize) -> u16 {
        self.fixed.insert(index);
        self.lease(index)
    }

    /// Node `index`'s gossip port, leasing its block on first use.
    fn lease(&mut self, index: usize) -> u16 {
        self.ports
            .entry(index)
            .or_insert_with(|| reserve_port_block_lease(PORTS_PER_NODE))
            .base
    }

    fn gossip(&mut self, index: usize) -> SocketAddr {
        local(self.gossip_port(index))
    }

    /// Start one fully wired node: the same subsystems `bun --cluster` runs.
    async fn start_node(
        &mut self,
        index: usize,
        seeds: Vec<SocketAddr>,
        schedule: bool,
        operator: Option<reliaburger::sesame::types::ApiToken>,
    ) -> WiredNode {
        self.start_node_with(index, seeds, schedule, operator, NodePlacement::default())
            .await
    }

    /// Start a node that schedules, labelled `rack=<rack>`, whose API
    /// leaves a dead peer out of cluster-wide reads once gossip says so.
    async fn start_racked_node(
        &mut self,
        index: usize,
        seeds: Vec<SocketAddr>,
        operator: reliaburger::sesame::types::ApiToken,
        rack: &str,
    ) -> WiredNode {
        let placement = NodePlacement {
            labels: BTreeMap::from([("rack".to_string(), rack.to_string())]),
            membership: Some(MembershipSource::Gossip),
            test_operations: false,
            task_arrays: false,
        };
        self.start_node_with(index, seeds, true, Some(operator), placement)
            .await
    }

    async fn start_node_with(
        &mut self,
        index: usize,
        seeds: Vec<SocketAddr>,
        schedule: bool,
        operator: Option<reliaburger::sesame::types::ApiToken>,
        placement: NodePlacement,
    ) -> WiredNode {
        // A fresh block can't fail the same way twice in a row unless the
        // host is out of ports, so a few attempts are plenty.
        const ATTEMPTS: usize = 3;
        for attempt in 1..=ATTEMPTS {
            let movable = !self.fixed.contains(&index);
            let gossip_port = self.lease(index);
            let started = try_start_wired_node(self.node_options(
                index,
                gossip_port,
                seeds.clone(),
                schedule,
                operator.clone(),
                &placement,
            ))
            .await;
            match started {
                Ok(node) => {
                    self.fixed.insert(index);
                    return node;
                }
                // The node never started and nobody knows its ports yet, so
                // it can move to a fresh block (#2597). Dropping the old
                // lease lets whatever holds the port finish with it.
                Err(error) if movable && is_port_taken(&error) && attempt < ATTEMPTS => {
                    eprintln!(
                        "fixture: fo{index} couldn't bind its block at {gossip_port} ({error}); \
                         leasing another"
                    );
                    self.ports.remove(&index);
                }
                Err(error) => panic!("cannot start wired node fo{index}: {error}"),
            }
        }
        unreachable!("the last attempt returns or panics")
    }

    /// The options every failover node starts with.
    fn node_options(
        &self,
        index: usize,
        gossip_port: u16,
        seeds: Vec<SocketAddr>,
        schedule: bool,
        operator: Option<reliaburger::sesame::types::ApiToken>,
        placement: &NodePlacement,
    ) -> WiredNodeOptions {
        WiredNodeOptions {
            name: format!("fo{index}"),
            gossip_port,
            seeds,
            // Cancelling a node's own token kills that node only.
            shutdown: self.root.child_token(),
            data_root: self.data.path().to_path_buf(),
            stale_report_timeout_secs: 10,
            stale_node_grace: None,
            metrics_rollup: None,
            scheduler: schedule.then_some(reliaburger::config::node::ReconstructionSection {
                report_threshold_percent: 80,
                learning_period_timeout_secs: 5,
                large_cluster_timeout_secs: 10,
                large_cluster_node_count: 5000,
            }),
            lease_reaper: false,
            // The two worker nodes have no Raft view, so peers come from the
            // gossip directory.
            membership: placement.membership.unwrap_or(MembershipSource::Directory),
            service_identity: Some(RETIREMENT_SERVICE_TOKEN.into()),
            operator_token: operator,
            fault_injection: placement.test_operations,
            labels: placement.labels.clone(),
            keep_data_dir: false,
            task_arrays: placement
                .task_arrays
                .then(|| task_array_service(&self.data.path().join(format!("fo{index}-tasks")))),
            task_arrays_on_agent_budget: None,
            process_only: false,
            council_size_cap: None,
            node_identity: None,
            producer_release: false,
        }
    }
}

/// Where a node sits: its labels, and where its API learns its peers.
#[derive(Default)]
struct NodePlacement {
    labels: BTreeMap<String, String>,
    /// The gossip directory when `None`.
    membership: Option<MembershipSource>,
    /// Serve the development test policy, which lets a client take test
    /// leases.
    test_operations: bool,
    /// Run a task-array node, as every bun does, so the leader's task sync
    /// gets an answer, and with it each node's live job-chunk count (the OS
    /// rollout reads it, #661, #3098).
    task_arrays: bool,
}

/// A task-array service with a node that runs fake tasks, under `data`.
fn task_array_service(
    data: &std::path::Path,
) -> Arc<reliaburger::bun::task_array_leader::TaskArrayService> {
    use reliaburger::bun::task_array_node::{NodeRunner, TaskArrayNode, TaskArrayNodeConfig};
    let node = TaskArrayNode::new(
        TaskArrayNodeConfig {
            root: data.join("task-arrays"),
            policy: reliaburger::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec![std::path::PathBuf::from("/usr/local/bin/rb-task")],
                mount_isolation: false,
            },
            default_concurrency: 4,
            backoff: (Duration::from_millis(1), Duration::from_millis(5)),
            group_commit: reliaburger::bun::task_ledger::GroupCommit {
                interval: Duration::from_millis(20),
                max_records: 4096,
            },
            audit_dir: None,
        },
        NodeRunner::Fake(reliaburger::bun::task_executor::FakeRunner::new(
            Duration::from_micros(200),
            |_| reliaburger::bun::task_executor::AttemptOutcome::Exited { code: 0 },
        )),
    );
    Arc::new(
        reliaburger::bun::task_array_leader::TaskArrayService::with_timings(
            Some(Arc::new(node)),
            Duration::from_millis(200),
            Duration::from_secs(3),
        ),
    )
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.root.cancel();
        // A node that ran as root may leave an identity tmpfs mounted, which
        // `TempDir` alone can't remove. Panicking here could abort a test
        // that is already unwinding, so a failure is only reported.
        if let Err(error) = clear_fixture_dir(self.data.path()) {
            eprintln!(
                "cannot clear fixture directory {}: {error}",
                self.data.path().display()
            );
        }
    }
}

/// The voter set that every listed member has applied, once they all agree.
///
/// A node's Raft metrics show a membership entry as soon as it is appended,
/// before it commits, and a joint configuration reports the union of its old
/// and new voters. So the leader can show three voters while it is still
/// half-way from `{a, b}` to `{a, b, c}`. Killing it then leaves the
/// survivors on a joint configuration whose old half needs the dead leader,
/// and no election can succeed. Only a uniform configuration which every
/// survivor has applied (so it is committed) makes a leader kill safe.
fn settled_voters(nodes: &[&WiredNode]) -> Option<BTreeSet<u64>> {
    let mut agreed: Option<(openraft::LogId<u64>, BTreeSet<u64>)> = None;
    for node in nodes {
        let metrics = node.metrics_rx.borrow();
        let stored = &metrics.membership_config;
        let membership = stored.membership();
        let log_id = (*stored.log_id())?;
        if membership.get_joint_config().len() != 1
            || metrics.last_applied.is_none_or(|applied| applied < log_id)
        {
            return None;
        }
        let voters: BTreeSet<u64> = membership.voter_ids().collect();
        match &agreed {
            None => agreed = Some((log_id, voters)),
            Some((agreed_id, agreed_voters))
                if *agreed_id == log_id && *agreed_voters == voters => {}
            Some(_) => return None,
        }
    }
    agreed.map(|(_, voters)| voters)
}

/// The nodes at `indexes`, for helpers that take a slice of references.
fn pick<'a>(nodes: &'a [WiredNode], indexes: &[usize]) -> Vec<&'a WiredNode> {
    indexes.iter().map(|&index| &nodes[index]).collect()
}

/// The index of whichever node in `among` leads right now, if one does.
///
/// Leadership can move at any moment under load (an election timeout on a
/// busy host is enough), so tests ask each time rather than assuming the
/// bootstrap node, or the last leader they saw, still leads.
async fn leader_of(nodes: &[WiredNode], among: &[usize]) -> Option<usize> {
    for &index in among {
        if nodes[index].is_leader().await {
            return Some(index);
        }
    }
    None
}

async fn wait_for_leader(nodes: &[WiredNode], among: &[usize], timeout: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(leader) = leader_of(nodes, among).await {
            return leader;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no leader among {:?} within {timeout:?}",
            pick(nodes, among)
                .iter()
                .map(|node| &node.name)
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The current leader's aggregated reports, if a node in `among` leads.
async fn leader_state(nodes: &[WiredNode], among: &[usize]) -> Option<AggregatedState> {
    let leader = leader_of(nodes, among).await?;
    Some(nodes[leader].aggregated_rx.borrow().clone())
}

/// Write `request` through whichever node in `among` leads, retrying while
/// leadership moves. A `SchedulingDecision` is wrapped in the leader's own
/// `SchedulingDecisions` precondition at each attempt.
async fn write_through_leader(
    nodes: &[WiredNode],
    among: &[usize],
    request: RaftRequest,
) -> CouncilResponse {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let leader = wait_for_leader(nodes, among, Duration::from_secs(30)).await;
        let council = &nodes[leader].council;
        let attempt = match &request {
            RaftRequest::SchedulingDecision(decision) => RaftRequest::SchedulingDecisions {
                expected_log_id: council.desired_state().await.last_applied_log,
                decisions: vec![decision.clone()],
            },
            request => request.clone(),
        };
        match council.write(attempt).await {
            Ok(response) => return response,
            // Not appended anywhere, so the retry can't apply it twice.
            Err(error @ CouncilError::ForwardToLeader { .. }) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "leadership kept moving: {error}"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(error) => panic!("write through {} failed: {error}", nodes[leader].name),
        }
    }
}

async fn wait_until(what: &str, timeout: Duration, mut cond: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cond().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Node names whose report (in `state`) lists a running `app`.
fn nodes_reporting_app(state: &AggregatedState, app: &str) -> usize {
    state
        .reports
        .values()
        .filter(|report| report.running_apps.iter().any(|a| a.app_name == app))
        .count()
}

fn daemonset_spec(command_seconds: u32) -> reliaburger::config::app::AppSpec {
    toml::from_str(&format!(
        r#"
        script = "exec sleep {command_seconds}"
        replicas = "*"
        "#
    ))
    .unwrap()
}

/// A single-replica app with a port, so it lands on exactly one node and
/// becomes a resolvable service with a backend.
fn ported_service_spec(name_port: u16) -> reliaburger::config::app::AppSpec {
    // The test listens on the app's port, so its implicit TCP check passes
    // (#634).
    cluster_support::assert_listening(name_port);
    toml::from_str(&format!(
        r#"
        script = "exec sleep 600"
        replicas = 1
        port = {name_port}
        "#
    ))
    .unwrap()
}

/// Which node (by name) currently reports running `app`, if any.
fn node_running_app(state: &AggregatedState, app: &str) -> Option<String> {
    state
        .reports
        .iter()
        .find(|(_, report)| report.running_apps.iter().any(|a| a.app_name == app))
        .map(|(node_id, _)| node_id.0.clone())
}

/// Kill `node` the way `kill -9` would: its spawned tasks and its
/// in-process Raft core both stop.
async fn kill(node: &WiredNode) {
    node.shutdown.cancel();
    // The cancellation token stops the node's spawned tasks (RPC server,
    // gossip, reporting), but the in-process Raft core only dies with an
    // explicit shutdown.
    node.council.shutdown().await.ok();
}

/// A three-voter cluster's roles once its membership settles: the leader and
/// the two other nodes, so a test never assumes which node won.
async fn settled_roles(nodes: &[WiredNode]) -> (usize, [usize; 2]) {
    wait_until(
        "three settled voters",
        Duration::from_secs(60),
        async || settled_voters(&pick(nodes, &[0, 1, 2])).is_some_and(|voters| voters.len() == 3),
    )
    .await;
    let leader = wait_for_leader(nodes, &[0, 1, 2], Duration::from_secs(30)).await;
    let mut others = (0..3).filter(|&index| index != leader);
    let (Some(first), Some(second)) = (others.next(), others.next()) else {
        unreachable!("three nodes have two that don't lead");
    };
    (leader, [first, second])
}

/// 12b.4: a service deployed on node B resolves + routes from node A. Every
/// node overlays the leader's replicated endpoint catalogue onto its local
/// service map, so cross-node resolution works even though the backend runs
/// elsewhere. Also proves the catalogue survives a leader change.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn service_on_one_node_resolves_and_survives_leader_change_from_another() {
    let port = cluster_support::listening_port();
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let mut fixture = Fixture::new();
    // Three nodes, all voters (cap is seven): killing the leader leaves a
    // two-node quorum, so a survivor takes over cleanly. Three keeps the
    // election light while still proving cross-node resolve + failover.
    const N: usize = 3;
    let all: Vec<usize> = (0..N).collect();
    let mut nodes = Vec::with_capacity(N);
    nodes.push(fixture.start_node(100, vec![], true, None).await);
    for index in 101..(100 + N) {
        let seed = fixture.gossip(100);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }

    // Wait for the council to commit all three as voters before deploying:
    // killing the leader before the voter set settles can leave the survivors
    // without a committed quorum, and election stalls.
    wait_until(
        "three settled voters",
        Duration::from_secs(60),
        async || settled_voters(&pick(&nodes, &all)).is_some_and(|voters| voters.len() == N),
    )
    .await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == N)
        },
    )
    .await;

    // Deploy one replica of a ported service via the leader.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("redis", "default"),
            spec: Box::new(ported_service_spec(port)),
        },
    )
    .await;

    // Wait until exactly one node reports it running.
    let mut host_node = None;
    wait_until(
        "redis running on some node",
        Duration::from_secs(90),
        async || {
            host_node = leader_state(&nodes, &all)
                .await
                .and_then(|state| node_running_app(&state, "redis"));
            host_node.is_some()
        },
    )
    .await;
    let host_node = host_node.unwrap();
    eprintln!("redis landed on {host_node}");

    // Pick a DIFFERENT node and resolve the service from it. The catalogue is
    // replicated + polled, so this node reaches redis though it runs elsewhere.
    let other = nodes
        .iter()
        .find(|n| n.name != host_node)
        .expect("a node other than the host");
    wait_until(
        "redis resolves with a healthy backend from another node",
        Duration::from_secs(60),
        async || match other.resolve("redis").await {
            Some(info) => info.healthy_backends >= 1,
            None => false,
        },
    )
    .await;
    let info = other.resolve("redis").await.expect("resolves");
    assert_eq!(info.app_name, "redis");
    assert_eq!(info.port, port);
    assert!(info.total_backends >= 1, "cross-node backend missing");

    // Kill the leader; a survivor takes over. The replicated catalogue must
    // survive the leader change: the same other-node resolution still works.
    let old_leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    kill(&nodes[old_leader]).await;
    let survivors: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&index| index != old_leader)
        .collect();
    wait_for_leader(&nodes, &survivors, Duration::from_secs(90)).await;

    // A surviving node still resolves redis from the post-failover catalogue,
    // whether or not the replica had to move.
    let resolver = &nodes[survivors[0]];
    wait_until(
        "redis still resolves after the leader change",
        Duration::from_secs(90),
        async || match resolver.resolve("redis").await {
            Some(info) => info.total_backends >= 1,
            None => false,
        },
    )
    .await;

    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// A ported service with an ingress route on `host`, plus `extra` ingress
/// settings.
fn ingress_service_spec(port: u16, host: &str, extra: &str) -> reliaburger::config::app::AppSpec {
    // The test listens on the app's port, so its implicit TCP check passes
    // (#634).
    cluster_support::assert_listening(port);
    toml::from_str(&format!(
        r#"
        script = "exec sleep 600"
        replicas = 1
        port = {port}
        [ingress]
        host = "{host}"
        {extra}
        "#
    ))
    .unwrap()
}

/// #700: one app with an ingress route no node can install (`tls =
/// "acme"` before 0.4.0) made every node refuse every later catalogue, so discovery and
/// ingress froze cluster-wide. `relish apply` now refuses that spec; the
/// test writes it straight to the council to stand for one admitted before
/// the check. Every node must skip that one route and keep publishing.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn invalid_ingress_on_one_app_leaves_discovery_working_cluster_wide() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let mut fixture = Fixture::new();
    const N: usize = 3;
    let all: Vec<usize> = (0..N).collect();
    let mut nodes = Vec::with_capacity(N);
    nodes.push(fixture.start_node(200, vec![], true, None).await);
    for index in 201..(200 + N) {
        let seed = fixture.gossip(200);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    wait_until(
        "three settled voters",
        Duration::from_secs(60),
        async || settled_voters(&pick(&nodes, &all)).is_some_and(|voters| voters.len() == N),
    )
    .await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == N)
        },
    )
    .await;

    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("broken", "default"),
            spec: Box::new(ingress_service_spec(
                cluster_support::listening_port(),
                "broken.local",
                "tls = \"letsencrypt\"",
            )),
        },
    )
    .await;
    wait_until(
        "broken running on some node",
        Duration::from_secs(90),
        async || {
            leader_state(&nodes, &all)
                .await
                .and_then(|state| node_running_app(&state, "broken"))
                .is_some()
        },
    )
    .await;

    // Deployed after the bad route: it reaches every node only if the
    // catalogue keeps advancing past it.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("redis", "default"),
            spec: Box::new(ingress_service_spec(
                cluster_support::listening_port(),
                "redis.local",
                "",
            )),
        },
    )
    .await;
    wait_until(
        "redis resolves and routes on every node",
        Duration::from_secs(90),
        async || {
            for node in &nodes {
                let resolves = node
                    .resolve("redis")
                    .await
                    .is_some_and(|info| info.healthy_backends >= 1);
                let routes = node.routes().await;
                let routed = routes
                    .iter()
                    .any(|route| route.host == "redis.local" && route.healthy_backends >= 1);
                if !resolves || !routed {
                    return false;
                }
            }
            true
        },
    )
    .await;
    for node in &nodes {
        assert!(
            node.resolve("broken").await.is_some(),
            "{}: the bad app's own service must still resolve",
            node.name
        );
        assert!(
            !node
                .routes()
                .await
                .iter()
                .any(|route| route.host == "broken.local"),
            "{}: the invalid route must never be installed",
            node.name
        );
    }

    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// A one-replica ported service at `version`: the version only changes
/// the environment, so writing a new one rolls the app.
///
/// It ignores SIGTERM, so stopping the old instance takes the whole
/// `drain_timeout` before the kill, the way a real server finishing its
/// requests does. That holds the rollout between "old instance stopping"
/// and "new instance finalised" for longer than a report interval.
///
/// It's an image app, as the burger demo's `cheese` is: each container has
/// its own address, so it rolls surge-first. A host app with a port shares
/// the node's port and rolls stop-first (#2599).
fn versioned_service_spec(port: u16, version: &str) -> reliaburger::config::app::AppSpec {
    // The test listens on the app's port, so its implicit TCP check passes
    // (#634).
    cluster_support::assert_listening(port);
    toml::from_str(&format!(
        r#"
        image = "cheese:{version}"
        command = ["/bin/sh", "-c", "trap '' TERM; while true; do sleep 0.2; done"]
        replicas = 1
        port = {port}
        [env]
        VERSION = "{version}"
        [deploy]
        drain_timeout = "3s"
        "#
    ))
    .unwrap()
}

/// #1353: rolling a one-replica service with the default `max_surge = 1`,
/// `max_unavailable = 0` must keep a healthy backend in every node's view
/// the whole way through. The burger demo's `cheese` showed 3 to 6 s in
/// which no node had one, and callers got `EPERM` from the connect hook.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn one_replica_rollout_keeps_a_healthy_backend_on_every_node() {
    let port = cluster_support::listening_port();
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let mut fixture = Fixture::new();
    const N: usize = 3;
    let all: Vec<usize> = (0..N).collect();
    let mut nodes = Vec::with_capacity(N);
    nodes.push(fixture.start_node(300, vec![], true, None).await);
    for index in 301..(300 + N) {
        let seed = fixture.gossip(300);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    wait_until(
        "three settled voters",
        Duration::from_secs(60),
        async || settled_voters(&pick(&nodes, &all)).is_some_and(|voters| voters.len() == N),
    )
    .await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == N)
        },
    )
    .await;

    let app_id = AppId::new("cheese", "default");
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: Box::new(versioned_service_spec(port, "v1")),
        },
    )
    .await;
    wait_until(
        "cheese v1 resolves with a healthy backend on every node",
        Duration::from_secs(90),
        async || {
            for node in &nodes {
                let healthy = node
                    .resolve("cheese")
                    .await
                    .is_some_and(|info| info.healthy_backends >= 1);
                if !healthy {
                    return false;
                }
            }
            true
        },
    )
    .await;
    // Local and remote views name a backend differently (instance id here,
    // `node:ip:port` elsewhere), but its host port is the same everywhere.
    let original: BTreeSet<u16> = nodes[0]
        .resolve("cheese")
        .await
        .expect("cheese resolves")
        .backends
        .into_iter()
        .map(|backend| backend.host_port)
        .collect();

    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id,
            spec: Box::new(versioned_service_spec(port, "v2")),
        },
    )
    .await;

    // Sample every node's installed view until each one names only the
    // replacement, healthy. Every sample must have a healthy backend.
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(120);
    let mut gaps: Vec<String> = Vec::new();
    loop {
        let mut rolled = 0;
        for node in &nodes {
            let view = node.resolve("cheese").await;
            let at = started.elapsed();
            if !view.as_ref().is_some_and(|info| info.healthy_backends >= 1) {
                gaps.push(format!("{} at {at:?}: {view:?}", node.name));
            }
            let replaced = view.is_some_and(|info| {
                !info.backends.is_empty()
                    && info
                        .backends
                        .iter()
                        .all(|backend| backend.healthy && !original.contains(&backend.host_port))
            });
            if replaced {
                rolled += 1;
            }
        }
        if rolled == N {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the rollout of cheese v2 never reached every node's view; gaps: {gaps:#?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        gaps.is_empty(),
        "a one-replica rollout left nodes without a healthy cheese backend \
         ({} samples):\n{}",
        gaps.len(),
        gaps.join("\n")
    );

    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// A two-replica blue-green service at `version`, pinned by the `bg=yes`
/// label, with an ingress route on `bg.local`. Like
/// [`versioned_service_spec`] it ignores SIGTERM, so blue keeps serving
/// through its whole `drain_timeout` while it retires.
fn blue_green_service_spec(port: u16, version: &str) -> reliaburger::config::app::AppSpec {
    // The test listens on the app's port, so its implicit TCP check passes
    // (#634).
    cluster_support::assert_listening(port);
    toml::from_str(&format!(
        r#"
        image = "bg:{version}"
        command = ["/bin/sh", "-c", "trap '' TERM; while true; do sleep 0.2; done"]
        replicas = 2
        port = {port}
        [env]
        VERSION = "{version}"
        [ingress]
        host = "bg.local"
        [placement]
        required = ["bg=yes"]
        [deploy]
        strategy = "blue-green"
        drain_timeout = "3s"
        "#
    ))
    .unwrap()
}

/// The host ports `node` resolves `bg` to, once it resolves to `replicas`
/// healthy backends.
async fn serving_bg_ports(node: &WiredNode, replicas: usize) -> Option<BTreeSet<u16>> {
    let info = node.resolve("bg").await?;
    (info.healthy_backends == replicas
        && info.backends.len() == replicas
        && info.backends.iter().all(|backend| backend.healthy))
    .then(|| {
        info.backends
            .iter()
            .map(|backend| backend.host_port)
            .collect()
    })
}

/// Sample every node's service view and ingress route for `bg` every 50 ms
/// until each one names only backends outside `before`, all healthy.
/// Returns every sample that had no healthy backend: each is a moment a
/// request through that node's ingress would have got a 502.
async fn sample_blue_green_switch(nodes: &[WiredNode], before: &BTreeSet<u16>) -> Vec<String> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(120);
    let mut gaps = Vec::new();
    loop {
        let mut switched = 0;
        for node in nodes {
            let view = node.resolve("bg").await;
            let route = node
                .routes()
                .await
                .into_iter()
                .find(|route| route.host == "bg.local");
            let at = started.elapsed();
            if !view.as_ref().is_some_and(|info| info.healthy_backends >= 1) {
                gaps.push(format!("{} view at {at:?}: {view:?}", node.name));
            }
            if !route
                .as_ref()
                .is_some_and(|route| route.healthy_backends >= 1)
            {
                gaps.push(format!("{} ingress route at {at:?}: {route:?}", node.name));
            }
            if view.is_some_and(|info| {
                !info.backends.is_empty()
                    && info
                        .backends
                        .iter()
                        .all(|backend| backend.healthy && !before.contains(&backend.host_port))
            }) {
                switched += 1;
            }
        }
        if switched == nodes.len() {
            return gaps;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the blue-green switch never reached every node's view; gaps: {gaps:#?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// #2714: a blue-green switch, and the rollback after it, must keep a
/// healthy backend in every node's view and ingress route the whole way
/// through. The soak polled a two-replica blue-green app, pinned to one
/// node, through another node's ingress, and every switch failed 2 to 9 s
/// of requests with 502: retiring blue fenced it out of the leader's
/// catalogue at once, and green arrived there only with the pinned node's
/// next report.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn blue_green_switch_and_rollback_keep_a_healthy_backend_on_every_node() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let mut fixture = Fixture::new();
    const N: usize = 3;
    let port = cluster_support::listening_port();
    let all: Vec<usize> = (0..N).collect();
    let mut nodes = Vec::with_capacity(N);
    nodes.push(fixture.start_node(310, vec![], true, None).await);
    let seed = fixture.gossip(310);
    nodes.push(fixture.start_node(311, vec![seed], true, None).await);
    // Both replicas on one node, as in the soak: no other node's replica
    // can serve while this one switches.
    let pinned = NodePlacement {
        labels: BTreeMap::from([("bg".to_string(), "yes".to_string())]),
        ..NodePlacement::default()
    };
    nodes.push(
        fixture
            .start_node_with(312, vec![seed], true, None, pinned)
            .await,
    );
    wait_until(
        "three settled voters",
        Duration::from_secs(60),
        async || settled_voters(&pick(&nodes, &all)).is_some_and(|voters| voters.len() == N),
    )
    .await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == N)
        },
    )
    .await;

    let app_id = AppId::new("bg", "default");
    let mut serving = BTreeSet::new();
    for (step, version) in ["v1", "v2", "v1"].into_iter().enumerate() {
        write_through_leader(
            &nodes,
            &all,
            RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(blue_green_service_spec(port, version)),
            },
        )
        .await;
        if step > 0 {
            // v1 to v2 is the switch, v2 back to v1 the rollback.
            let gaps = sample_blue_green_switch(&nodes, &serving).await;
            assert!(
                gaps.is_empty(),
                "the switch to {version} left nodes without a healthy bg backend \
                 ({} samples):\n{}",
                gaps.len(),
                gaps.join("\n")
            );
        }
        let mut settled = None;
        wait_until(
            "bg resolves to two healthy backends on every node",
            Duration::from_secs(90),
            async || {
                let mut seen = None;
                for node in &nodes {
                    let Some(ports) = serving_bg_ports(node, 2).await else {
                        return false;
                    };
                    if seen.get_or_insert_with(|| ports.clone()) != &ports {
                        return false;
                    }
                }
                settled = seen;
                true
            },
        )
        .await;
        let next = settled.expect("bg settled");
        assert!(
            next.is_disjoint(&serving),
            "{version} still serves from an earlier fleet: {next:?} after {serving:?}"
        );
        serving = next;
    }

    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// A one-replica service pinned by the `health=yes` label whose `tcp`
/// health check probes `check_port`, a listener the test opens and closes
/// (#634). The process itself only sleeps, so the check alone decides.
fn health_checked_spec(
    port: u16,
    check_port: u16,
    version: &str,
    strategy: &str,
) -> reliaburger::config::app::AppSpec {
    toml::from_str(&format!(
        r#"
        image = "ready:{version}"
        command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 0.2; done"]
        replicas = 1
        port = {port}
        [env]
        VERSION = "{version}"
        [placement]
        required = ["health=yes"]
        [health]
        protocol = "tcp"
        port = {check_port}
        interval = 1
        timeout = 1
        threshold_unhealthy = 1
        threshold_healthy = 1
        restart_after = 300
        [deploy]
        strategy = "{strategy}"
        drain_timeout = "2s"
        health_timeout = "10s"
        "#
    ))
    .unwrap()
}

/// Three nodes, the third labelled `health=yes`, settled and reporting.
async fn health_cluster(fixture: &mut Fixture, first: usize) -> Vec<WiredNode> {
    let all: Vec<usize> = (0..3).collect();
    let mut nodes = Vec::with_capacity(3);
    nodes.push(fixture.start_node(first, vec![], true, None).await);
    let seed = fixture.gossip(first);
    nodes.push(fixture.start_node(first + 1, vec![seed], true, None).await);
    let pinned = NodePlacement {
        labels: BTreeMap::from([("health".to_string(), "yes".to_string())]),
        ..NodePlacement::default()
    };
    nodes.push(
        fixture
            .start_node_with(first + 2, vec![seed], true, None, pinned)
            .await,
    );
    wait_until(
        "three settled voters",
        Duration::from_secs(60),
        async || settled_voters(&pick(&nodes, &all)).is_some_and(|voters| voters.len() == 3),
    )
    .await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;
    nodes
}

/// Whether every node's view of `app` has exactly `healthy` healthy
/// backends.
async fn every_node_sees_healthy(nodes: &[WiredNode], app: &str, healthy: usize) -> bool {
    for node in nodes {
        if node
            .resolve(app)
            .await
            .is_none_or(|info| info.healthy_backends != healthy)
        {
            return false;
        }
    }
    true
}

/// The restart count of `app`'s instances on `node`.
async fn restarts_of(node: &WiredNode, app: &str) -> Vec<u32> {
    let (response, answer) = tokio::sync::oneshot::channel();
    if node
        .cmd_tx
        .send(reliaburger::bun::agent::AgentCommand::Status { response })
        .await
        .is_err()
    {
        return Vec::new();
    }
    answer
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|instance| instance.app_name == app)
        .map(|instance| instance.restart_count)
        .collect()
}

/// #634: an instance whose check starts failing leaves every node's view
/// (and so Onion and the ingress on every node) within one report, comes
/// back once the check passes again, and isn't restarted: withdrawing is
/// cheap and undoes itself, restarting comes only after `restart_after`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_not_ready_instance_leaves_every_nodes_view_and_returns_without_a_restart() {
    let port = bun_process::reserve_port_block(1);
    // The test drops and binds this port again, and a port from `bind(0)`
    // can be another process's in between (#3030).
    // Leased before the cluster starts (#3141): a lease's free-port check
    // binds the port, and on macOS a workload the nodes spawn meanwhile can
    // inherit that socket and keep the port for its life (#2597), so the
    // test's own bind fails with "Address already in use".
    let check_port = bun_process::reserve_port_block(1);
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let mut fixture = Fixture::new();
    let nodes = health_cluster(&mut fixture, 320).await;
    let all: Vec<usize> = (0..3).collect();
    let listener = std::net::TcpListener::bind(("127.0.0.1", check_port)).unwrap();

    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("ready", "default"),
            spec: Box::new(health_checked_spec(port, check_port, "v1", "rolling")),
        },
    )
    .await;
    wait_until(
        "ready is routable on every node",
        Duration::from_secs(90),
        async || every_node_sees_healthy(&nodes, "ready", 1).await,
    )
    .await;
    let before = restarts_of(&nodes[2], "ready").await;
    assert_eq!(before.len(), 1, "one instance on the labelled node");

    // The check fails: the node withdraws it, and the leader's next
    // catalogue takes it out of the other nodes' views.
    drop(listener);
    wait_until(
        "ready is withdrawn on every node",
        Duration::from_secs(30),
        async || every_node_sees_healthy(&nodes, "ready", 0).await,
    )
    .await;

    // The check passes again: back everywhere, with no restart.
    let listener = std::net::TcpListener::bind(("127.0.0.1", check_port)).unwrap();
    wait_until(
        "ready is routable on every node again",
        Duration::from_secs(30),
        async || every_node_sees_healthy(&nodes, "ready", 1).await,
    )
    .await;
    assert_eq!(
        restarts_of(&nodes[2], "ready").await,
        before,
        "the instance was restarted while it was only not ready"
    );
    drop(listener);
    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// #634: a blue-green deploy whose green set never becomes ready never takes
/// traffic: every node keeps routing to blue alone through the attempt and
/// after the rollback.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_blue_green_whose_green_is_never_ready_never_takes_traffic() {
    let port = bun_process::reserve_port_block(1);
    // Leased, as every check port here, not from `bind(0)` (#3030).
    // Leased before the cluster starts (#3141): a lease's free-port check
    // binds the port, and on macOS a workload the nodes spawn meanwhile can
    // inherit that socket and keep the port for its life (#2597), so the
    // test's own bind fails with "Address already in use".
    let check_port = bun_process::reserve_port_block(1);
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let mut fixture = Fixture::new();
    let nodes = health_cluster(&mut fixture, 330).await;
    let all: Vec<usize> = (0..3).collect();
    let listener = std::net::TcpListener::bind(("127.0.0.1", check_port)).unwrap();
    // A port nothing listens on, so green's check can never pass: port 1,
    // below every ephemeral range, where a released `bind(0)` port could be
    // handed to another process that answers (#1844, #3030).
    let closed_port = 1;
    let app_id = AppId::new("ready", "default");

    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: Box::new(health_checked_spec(port, check_port, "v1", "blue-green")),
        },
    )
    .await;
    wait_until(
        "blue is routable on every node",
        Duration::from_secs(90),
        async || every_node_sees_healthy(&nodes, "ready", 1).await,
    )
    .await;
    let blue: BTreeSet<u16> = nodes[0]
        .resolve("ready")
        .await
        .expect("ready resolves")
        .backends
        .into_iter()
        .map(|backend| backend.host_port)
        .collect();

    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id,
            spec: Box::new(health_checked_spec(port, closed_port, "v2", "blue-green")),
        },
    )
    .await;
    // Past green's 10 s health_timeout and its rollback: every sample must
    // route only to blue, and to blue healthy.
    let started = tokio::time::Instant::now();
    let mut wrong = Vec::new();
    while started.elapsed() < Duration::from_secs(25) {
        for node in &nodes {
            let view = node.resolve("ready").await;
            let routed: BTreeSet<u16> = view
                .iter()
                .flat_map(|info| info.backends.iter())
                .filter(|backend| backend.healthy)
                .map(|backend| backend.host_port)
                .collect();
            if routed != blue {
                wrong.push(format!(
                    "{} at {:?}: {view:?}",
                    node.name,
                    started.elapsed()
                ));
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        wrong.is_empty(),
        "green took traffic or blue left it ({} samples):\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    drop(listener);
    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// A one-replica rolling service pinned by `health=yes`, like
/// [`health_checked_spec`], whose `tcp` check on `check_port` has a minute
/// to pass once (`health_timeout`, the bound a replacement is waited for,
/// and `startup_timeout`), and a `restart_after` far shorter than its slow
/// start (#634). `max_unavailable = 0`, so the old instance serves until
/// the new one is ready.
fn slow_start_spec(port: u16, check_port: u16, version: &str) -> reliaburger::config::app::AppSpec {
    toml::from_str(&format!(
        r#"
        image = "ready:{version}"
        command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 0.2; done"]
        replicas = 1
        port = {port}
        [env]
        VERSION = "{version}"
        [placement]
        required = ["health=yes"]
        [health]
        protocol = "tcp"
        port = {check_port}
        interval = 1
        timeout = 1
        threshold_unhealthy = 1
        threshold_healthy = 1
        startup_timeout = 60
        restart_after = 3
        [deploy]
        strategy = "rolling"
        max_surge = 1
        max_unavailable = 0
        drain_timeout = "2s"
        health_timeout = "60s"
        "#
    ))
    .unwrap()
}

/// `app`'s instances on `node`, as (id, state, restart count, host port).
async fn instances_of(node: &WiredNode, app: &str) -> Vec<(String, String, u32, Option<u16>)> {
    let (response, answer) = tokio::sync::oneshot::channel();
    if node
        .cmd_tx
        .send(reliaburger::bun::agent::AgentCommand::Status { response })
        .await
        .is_err()
    {
        return Vec::new();
    }
    answer
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|instance| instance.app_name == app)
        .map(|instance| {
            (
                instance.id,
                instance.state,
                instance.restart_count,
                instance.host_port,
            )
        })
        .collect()
}

/// The host ports each node routes `app` to as healthy, one set per node.
async fn healthy_ports(nodes: &[WiredNode], app: &str) -> Vec<BTreeSet<u16>> {
    let mut views = Vec::with_capacity(nodes.len());
    for node in nodes {
        let view = node.resolve(app).await;
        views.push(
            view.iter()
                .flat_map(|info| info.backends.iter())
                .filter(|backend| backend.healthy)
                .map(|backend| backend.host_port)
                .collect(),
        );
    }
    views
}

/// #634: a rolling deploy whose new instance opens its port only 20 s after
/// it starts. Through those 20 s the new instance is starting: it isn't
/// killed or replaced, no node routes to it, and the old instance keeps
/// serving everywhere. Once the port opens, every node moves to the new
/// instance with no sample lacking a healthy backend, and the deploy isn't
/// rolled back. With `health_timeout = "15s"` it fails: the deploy gives
/// the new instance up and rolls back.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_rollout_whose_port_opens_after_twenty_seconds_serves_throughout_and_stays() {
    let port = bun_process::reserve_port_block(1);
    // The new version's check port: free now, opened 20 s into the rollout.
    // Leased, so nobody else can take it, or answer on it, in those 20 s
    // (#3030).
    // Leased before the cluster starts (#3141): a lease's free-port check
    // binds the port, and on macOS a workload the nodes spawn meanwhile can
    // inherit that socket and keep the port for its life (#2597), so the
    // test's own bind fails with "Address already in use".
    let late_check = bun_process::reserve_port_block(1);
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let mut fixture = Fixture::new();
    let nodes = health_cluster(&mut fixture, 340).await;
    let all: Vec<usize> = (0..3).collect();
    let old_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let old_check = old_listener.local_addr().unwrap().port();
    let app_id = AppId::new("ready", "default");

    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: Box::new(slow_start_spec(port, old_check, "v1")),
        },
    )
    .await;
    wait_until(
        "v1 is routable on every node",
        Duration::from_secs(90),
        async || every_node_sees_healthy(&nodes, "ready", 1).await,
    )
    .await;
    let old: BTreeSet<u16> = healthy_ports(&nodes[..1], "ready").await.remove(0);
    assert_eq!(old.len(), 1, "one v1 backend: {old:?}");

    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id,
            spec: Box::new(slow_start_spec(port, late_check, "v2")),
        },
    )
    .await;

    // The port stays shut for 20 s. Every sample must route to v1 alone,
    // and once v2's instance appears it must stay the same instance,
    // starting, never restarted.
    let started = tokio::time::Instant::now();
    let mut wrong = Vec::new();
    let mut starter: Option<(String, Option<u16>)> = None;
    while started.elapsed() < Duration::from_secs(20) {
        for (node, routed) in nodes.iter().zip(healthy_ports(&nodes, "ready").await) {
            if routed != old {
                wrong.push(format!(
                    "{} at {:?} routes to {routed:?}, not v1's {old:?}",
                    node.name,
                    started.elapsed()
                ));
            }
        }
        for (id, state, restarts, host_port) in instances_of(&nodes[2], "ready").await {
            if host_port.is_some_and(|port| old.contains(&port)) {
                continue;
            }
            match &mut starter {
                None => starter = Some((id.clone(), host_port)),
                Some((first, _)) if *first != id => wrong.push(format!(
                    "at {:?} a second new instance {id} replaced {first}",
                    started.elapsed()
                )),
                Some((_, port)) => *port = port.or(host_port),
            }
            // Before its process is up it may still be pending, preparing
            // or starting; never ready, not-ready or restarted.
            let early = matches!(state.as_str(), "pending" | "preparing" | "starting");
            if !early || restarts != 0 {
                wrong.push(format!(
                    "at {:?} the new instance {id} is {state} with {restarts} restarts",
                    started.elapsed()
                ));
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (starter_id, starter_port) = starter.expect("v2's instance appeared within 20 s");
    let starter_port = starter_port.expect("v2's instance has a host port");

    // The port opens: every node moves to the starter, never without a
    // healthy backend on the way.
    let late = std::net::TcpListener::bind(("127.0.0.1", late_check)).unwrap();
    let opened = tokio::time::Instant::now();
    loop {
        let views = healthy_ports(&nodes, "ready").await;
        for (node, routed) in nodes.iter().zip(&views) {
            if routed.is_empty() {
                wrong.push(format!(
                    "{} at {:?} after the port opened has no healthy backend",
                    node.name,
                    opened.elapsed()
                ));
            }
        }
        if views
            .iter()
            .all(|routed| *routed == BTreeSet::from([starter_port]))
        {
            break;
        }
        assert!(
            opened.elapsed() < Duration::from_secs(60),
            "the nodes never moved to v2 once its port opened: {views:?}; {wrong:#?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Not rolled back: a few seconds on, the starter still serves, ready,
    // with no restart.
    tokio::time::sleep(Duration::from_secs(5)).await;
    for routed in healthy_ports(&nodes, "ready").await {
        assert_eq!(
            routed,
            BTreeSet::from([starter_port]),
            "v2 left traffic after it became ready"
        );
    }
    let now = instances_of(&nodes[2], "ready").await;
    assert!(
        now.iter().any(|(id, state, restarts, _)| *id == starter_id
            && state == "ready"
            && *restarts == 0),
        "v2's instance {starter_id} isn't ready and unrestarted: {now:?}"
    );
    assert!(
        wrong.is_empty(),
        "the slow starter took traffic, was replaced, or left a node without a backend \
         ({} samples):\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    drop((old_listener, late));
    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn eight_plus_node_cluster_reconciles_and_reports_through_leader_failover() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let mut fixture = Fixture::new();
    let all: Vec<usize> = (0..NODE_COUNT).collect();
    let mut nodes = Vec::with_capacity(NODE_COUNT);
    nodes.push(fixture.start_node(0, vec![], true, None).await);
    for index in 1..NODE_COUNT {
        let seed = fixture.gossip(0);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }

    // The council reconciler grows the voter set to its cap of seven; the
    // remaining two nodes stay workers — the H1 subjects.
    wait_until(
        "seven voters",
        Duration::from_secs(60),
        async || match leader_of(&nodes, &all).await {
            Some(leader) => nodes[leader].voter_count() == 7,
            None => false,
        },
    )
    .await;

    // (a) EVERY node reports to the leader — including the two outside the
    // council, which can only have found it through the gossip directory.
    wait_until(
        "all 9 nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == NODE_COUNT)
        },
    )
    .await;

    // The leader's committed membership is authoritative. Individual nodes'
    // metrics watches can trail that commit briefly, so counting each node's
    // local opinion here produced a false third "worker" in CI.
    let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    let voter_ids = nodes[leader].voter_ids();
    let workers: Vec<&WiredNode> = nodes
        .iter()
        .filter(|node| !voter_ids.contains(&node.raft_id))
        .collect();
    assert_eq!(workers.len(), 2, "expected exactly two non-voter workers");
    let reports = nodes[leader].aggregated_rx.borrow().reports.clone();
    for worker in &workers {
        assert!(
            reports.contains_key(&NodeId::new(&worker.name)),
            "non-voter {} must appear in the leader's aggregated reports",
            worker.name
        );
    }

    // (b) A daemonset app converges everywhere — on the workers too, which
    // requires their placement reconcilers to reach the leader's API.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("web", "default"),
            spec: Box::new(daemonset_spec(600)),
        },
    )
    .await;

    wait_until(
        "web running on all 9 nodes (per aggregated reports)",
        Duration::from_secs(90),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| nodes_reporting_app(&state, "web") == NODE_COUNT)
        },
    )
    .await;

    // (c) Kill the leader. A new leader must emerge, every survivor must
    // re-point its reporting and placement polling at it (without restart),
    // and coverage must recover in the new epoch — pre-failover reports
    // cannot satisfy it (CP5), so what we see below is all fresh truth.
    let old_leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    kill(&nodes[old_leader]).await;
    let survivors: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&index| index != old_leader)
        .collect();
    let new_leader = wait_for_leader(&nodes, &survivors, Duration::from_secs(60)).await;
    eprintln!(
        "killed leader {}, new leader {}",
        nodes[old_leader].name, nodes[new_leader].name
    );

    // Reporting coverage recovers on the NEW leader: all 8 survivors,
    // still running their daemonset instances.
    wait_until(
        "all 8 survivors reporting to the new leader with web running",
        Duration::from_secs(90),
        async || {
            leader_state(&nodes, &survivors).await.is_some_and(|state| {
                state.reports.len() == NODE_COUNT - 1
                    && nodes_reporting_app(&state, "web") == NODE_COUNT - 1
            })
        },
    )
    .await;

    // Placements still reconcile through the new leader: a fresh app
    // lands on every survivor, workers included.
    write_through_leader(
        &nodes,
        &survivors,
        RaftRequest::AppSpec {
            app_id: AppId::new("web2", "default"),
            spec: Box::new(daemonset_spec(600)),
        },
    )
    .await;

    wait_until(
        "web2 running on all 8 survivors after failover",
        Duration::from_secs(90),
        async || {
            leader_state(&nodes, &survivors)
                .await
                .is_some_and(|state| nodes_reporting_app(&state, "web2") == NODE_COUNT - 1)
        },
    )
    .await;

    fixture.root.cancel();
    // Give agents a moment to stop their sleep processes.
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// #1996: a node past the council cap never joins Raft, so its own term stays
/// 0. It used to take a gossip leader hint only up to term 10, so once the
/// cluster had had more elections than that, the workers lost the leader:
/// they stopped reporting and stopped polling for placements.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn workers_outside_raft_keep_the_leader_after_many_elections() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let target_term = reliaburger::cluster::directory::MAX_LEADER_HINT_TERM_LEAD + 5;

    let mut fixture = Fixture::new();
    let all: Vec<usize> = (0..NODE_COUNT).collect();
    let mut nodes = Vec::with_capacity(NODE_COUNT);
    nodes.push(fixture.start_node(0, vec![], true, None).await);
    for index in 1..NODE_COUNT {
        let seed = fixture.gossip(0);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    wait_until(
        "seven voters",
        Duration::from_secs(60),
        async || match leader_of(&nodes, &all).await {
            Some(leader) => nodes[leader].voter_count() == 7,
            None => false,
        },
    )
    .await;
    let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    let voter_ids = nodes[leader].voter_ids();
    let (voters, workers): (Vec<usize>, Vec<usize>) = all
        .iter()
        .copied()
        .partition(|&index| voter_ids.contains(&nodes[index].raft_id));
    assert_eq!(workers.len(), 2, "expected exactly two non-voter workers");

    // Force elections until the term is well past the old bound. Each
    // campaign from a follower raises its term above the leader's, which
    // makes the leader step down and a new election run.
    let mut next = 0;
    loop {
        let leader = wait_for_leader(&nodes, &voters, Duration::from_secs(60)).await;
        let term = nodes[leader].metrics_rx.borrow().current_term;
        if term > target_term {
            break;
        }
        let candidate = voters[next % voters.len()];
        next += 1;
        if candidate == leader {
            continue;
        }
        let _ = nodes[candidate].council.raft().trigger().elect().await;
        wait_until(
            &format!("a leader at a term above {term}"),
            Duration::from_secs(60),
            async || match leader_of(&nodes, &voters).await {
                Some(leader) => nodes[leader].metrics_rx.borrow().current_term > term,
                None => false,
            },
        )
        .await;
    }
    for &worker in &workers {
        assert_eq!(
            nodes[worker].metrics_rx.borrow().current_term,
            0,
            "{} learned a Raft term, so it doesn't test a node outside Raft",
            nodes[worker].name
        );
    }

    // Every node reports in the current epoch, the workers included.
    wait_until(
        "all 9 nodes reporting to the leader after the elections",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == NODE_COUNT)
        },
    )
    .await;

    // And the workers still poll for placements: a daemon set lands on all 9.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("web", "default"),
            spec: Box::new(daemonset_spec(600)),
        },
    )
    .await;
    wait_until(
        "web running on all 9 nodes after the elections",
        Duration::from_secs(90),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| nodes_reporting_app(&state, "web") == NODE_COUNT)
        },
    )
    .await;

    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// Ownership survives a real leader change even when the worker's local
/// placement journal is missing and it has missed the deletion entirely.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn lease_retirement_waits_for_paused_worker_across_leader_change() {
    use reliaburger::meat::{Placement, Resources, SchedulingDecision};
    use reliaburger::testkit::lease::{
        LeaseError, TestLease, cleanup_cluster_lease, now_unix_millis,
    };
    assert!(cluster_tests_enabled());
    let mut fixture = Fixture::new();
    let mut nodes = vec![fixture.start_node(200, vec![], false, None).await];
    for index in 201..203 {
        let seed = fixture.gossip(200);
        nodes.push(fixture.start_node(index, vec![seed], false, None).await);
    }
    let (leader, [follower, worker]) = settled_roles(&nodes).await;
    let all = [0, 1, 2];
    let now = now_unix_millis();
    let lease = TestLease::new(
        "failover".into(),
        "operator".into(),
        "operator".into(),
        "rbtest-failover".into(),
        now,
        now + 600_000,
    )
    .unwrap();
    let app_id = AppId::new("cleanup", &lease.namespace);
    let mut spec = ported_service_spec(cluster_support::listening_port());
    spec.namespace = Some(lease.namespace.clone());
    for request in [
        RaftRequest::TestLeaseCreate(lease.clone()),
        RaftRequest::TestLeaseAppSpec {
            lease_id: lease.lease_id.clone(),
            observed_at_unix_ms: now,
            app_id: app_id.clone(),
            spec: Box::new(spec),
        },
        RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: app_id.clone(),
            placements: vec![Placement {
                node_id: NodeId::new(&nodes[worker].name),
                resources: Resources::new(500, 1024 * 1024, 0),
                ordinal: 0,
            }],
        }),
    ] {
        assert!(!matches!(
            write_through_leader(&nodes, &all, request).await,
            CouncilResponse::Refused { .. }
        ));
    }
    wait_until(
        "worker running leased process",
        Duration::from_secs(30),
        async || {
            nodes[worker]
                .resolve("cleanup")
                .await
                .is_some_and(|view| view.total_backends == 1)
        },
    )
    .await;
    nodes[worker].reconciler.abort();
    let _ = (&mut nodes[worker].reconciler).await;
    let current = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    assert!(matches!(
        cleanup_cluster_lease(&nodes[current].council, "failover", None).await,
        Err(LeaseError::CleanupPending)
    ));
    let client = reqwest::Client::new();
    // A follower must never turn its possibly stale empty view into an
    // authoritative instruction to retire local work.
    let follower = if current == follower {
        leader
    } else {
        follower
    };
    assert_eq!(
        client
            .get(format!(
                "http://127.0.0.1:{}/v1/placements/{}",
                nodes[follower].api_port, nodes[worker].name
            ))
            .bearer_auth(RETIREMENT_SERVICE_TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let old_leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    nodes[old_leader].shutdown.cancel();
    nodes[old_leader].council.shutdown().await.unwrap();
    let survivors: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&index| index != old_leader)
        .collect();
    let successor = wait_for_leader(&nodes, &survivors, Duration::from_secs(60)).await;
    assert!(matches!(
        cleanup_cluster_lease(&nodes[successor].council, "failover", None).await,
        Err(LeaseError::CleanupPending)
    ));
    assert_eq!(
        nodes[successor].council.desired_state().await.test_leases["failover"]
            .placements
            .len(),
        1
    );
    // A fresh checkpoint cannot hide the still-live runtime from the leader's
    // retirement instruction. No local inventory is available on this restart.
    let checkpoint = tempfile::tempdir().unwrap();
    let resumed = spawn_placement_reconciler(
        nodes[worker].name.clone(),
        nodes[worker].metrics_rx.clone(),
        nodes[worker].directory_rx.clone(),
        2,
        Some(RETIREMENT_SERVICE_TOKEN.into()),
        nodes[worker].cmd_tx.clone(),
        nodes[worker].shutdown.clone(),
        reliaburger::cluster::ClusterHttp::plaintext(),
        Some(checkpoint.path().into()),
        reliaburger::config::node::RuntimeSection::default().stop_confirmation_timeout(),
        None,
    );
    wait_until(
        "confirmed worker retirement",
        Duration::from_secs(30),
        async || {
            let Some(current) = leader_of(&nodes, &survivors).await else {
                return false;
            };
            nodes[current].council.desired_state().await.test_leases["failover"]
                .placements
                .is_empty()
        },
    )
    .await;
    assert!(
        nodes[worker]
            .resolve("cleanup")
            .await
            .is_none_or(|view| view.total_backends == 0)
    );
    let current = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
    cleanup_cluster_lease(&nodes[current].council, "failover", None)
        .await
        .unwrap();
    assert!(
        !nodes[current]
            .council
            .desired_state()
            .await
            .test_leases
            .contains_key("failover")
    );
    fixture.root.cancel();
    resumed.await.unwrap();
}

/// An unreachable worker's duties can be resolved by the operator without
/// admitting its old identity when gossip or membership catches up later.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn decommissioned_worker_releases_cleanup_and_stays_retired_after_leader_change() {
    use reliaburger::cluster::retirement::DecommissionRequest;
    use reliaburger::meat::{Placement, Resources, SchedulingDecision};
    use reliaburger::testkit::lease::{
        LeaseError, TestLease, cleanup_cluster_lease, now_unix_millis,
    };
    assert!(cluster_tests_enabled());
    let operator = reliaburger::sesame::token::create_token(
        "operator",
        reliaburger::sesame::types::ApiRole::Admin,
        Default::default(),
        None,
    )
    .unwrap();
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(300, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 301..303 {
        let seed = fixture.gossip(300);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    // The worker to decommission is one that doesn't lead; the other
    // survivor is the follower the operator's request goes through.
    let (leader, [follower, worker]) = settled_roles(&nodes).await;
    let survivors = [leader, follower];
    let now = now_unix_millis();
    let lease = TestLease::new(
        "decommission".into(),
        "operator".into(),
        "operator".into(),
        "rbtest-decommission".into(),
        now,
        now + 600_000,
    )
    .unwrap();
    let app_id = AppId::new("cleanup", &lease.namespace);
    let mut spec = ported_service_spec(cluster_support::listening_port());
    spec.namespace = Some(lease.namespace.clone());
    for request in [
        RaftRequest::TestLeaseCreate(lease.clone()),
        RaftRequest::TestLeaseAppSpec {
            lease_id: lease.lease_id.clone(),
            observed_at_unix_ms: now,
            app_id: app_id.clone(),
            spec: Box::new(spec),
        },
        RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id,
            placements: vec![Placement {
                node_id: NodeId::new(&nodes[worker].name),
                resources: Resources::new(500, 1024 * 1024, 0),
                ordinal: 0,
            }],
        }),
    ] {
        assert!(!matches!(
            write_through_leader(&nodes, &[0, 1, 2], request).await,
            CouncilResponse::Refused { .. }
        ));
    }
    wait_until("worker workload", Duration::from_secs(30), async || {
        nodes[worker]
            .resolve("cleanup")
            .await
            .is_some_and(|view| view.total_backends == 1)
    })
    .await;
    // This is the operator's external shutdown, before the attestation.
    nodes[worker].shutdown.cancel();
    nodes[worker].council.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), nodes[worker].cmd_tx.closed())
        .await
        .unwrap();
    let current = wait_for_leader(&nodes, &survivors, Duration::from_secs(60)).await;
    assert!(matches!(
        cleanup_cluster_lease(&nodes[current].council, &lease.lease_id, None).await,
        Err(LeaseError::CleanupPending)
    ));
    let request = DecommissionRequest {
        node_id: nodes[worker].name.clone(),
        workloads_stopped: true,
        reason: "stopped for maintenance".into(),
    };
    // Use the real client and a follower to cover credential-preserving
    // forwarding (the API forwards whichever node leads by then).
    let client = reliaburger::relish::client::BunClient::new_with_token(
        &format!("http://127.0.0.1:{}", nodes[follower].api_port),
        Some(&operator.plaintext),
    );
    let record = client.decommission_node(&request).await.unwrap();
    assert_eq!(record.released_placements.get(&lease.lease_id), Some(&1));
    assert_eq!(client.decommission_node(&request).await.unwrap(), record);
    let current = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
    cleanup_cluster_lease(&nodes[current].council, &lease.lease_id, None)
        .await
        .unwrap();
    wait_until(
        "retired voter removed on both survivors",
        Duration::from_secs(30),
        async || {
            settled_voters(&pick(&nodes, &survivors))
                .is_some_and(|voters| !voters.contains(&nodes[worker].raft_id))
        },
    )
    .await;
    let worker_raft = local(fixture.gossip_port(300 + worker) + 1);
    let current = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
    assert!(
        nodes[current]
            .council
            .add_learner(
                nodes[worker].raft_id,
                reliaburger::council::CouncilNodeInfo::new(worker_raft, nodes[worker].name.clone())
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("retired")
    );
    let seeds = vec![fixture.gossip(300 + leader), fixture.gossip(300 + follower)];
    nodes.push(
        fixture
            .start_node(303, seeds, false, Some(operator.token.clone()))
            .await,
    );
    let replacement = 3;
    let members = [leader, follower, replacement];
    // Every survivor, not just the leader, must have applied the promotion
    // before the leader dies, or the election below can never be won.
    wait_until(
        "fresh replacement voter applied by every member",
        Duration::from_secs(60),
        async || {
            settled_voters(&pick(&nodes, &members)).is_some_and(|voters| {
                voters == members.iter().map(|&index| nodes[index].raft_id).collect()
            })
        },
    )
    .await;
    let old_leader = wait_for_leader(&nodes, &members, Duration::from_secs(30)).await;
    nodes[old_leader].shutdown.cancel();
    nodes[old_leader].council.shutdown().await.unwrap();
    let remaining: Vec<usize> = members
        .iter()
        .copied()
        .filter(|&index| index != old_leader)
        .collect();
    let successor = wait_for_leader(&nodes, &remaining, Duration::from_secs(60)).await;
    let state = nodes[successor].council.desired_state().await;
    assert_eq!(
        state.security_state.crl.retired_nodes[&nodes[worker].name],
        record
    );
    assert!(!state.test_leases.contains_key(&lease.lease_id));
    fixture.root.cancel();
}

/// The nodes the council has placed `app` on, by name.
async fn placed_nodes(nodes: &[WiredNode], among: &[usize], app: &str) -> BTreeSet<String> {
    let Some(leader) = leader_of(nodes, among).await else {
        return BTreeSet::new();
    };
    nodes[leader]
        .council
        .desired_state()
        .await
        .scheduling
        .get(&AppId::new(app, "default"))
        .into_iter()
        .flatten()
        .map(|placement| placement.node_id.0.clone())
        .collect()
}

/// A bun upgrade swapping `node`'s binary, with no orchestrator driving it:
/// the cordon record's second reason for the test below.
fn upgrade_holding(node: &str) -> reliaburger::upgrade::types::ClusterUpgradeState {
    use reliaburger::upgrade::types::{
        ClusterUpgradePhase, ClusterUpgradeState, NodeRole, NodeUpgradePhase, NodeUpgradeRecord,
        UpgradeDirection,
    };
    ClusterUpgradeState {
        upgrade_id: "up-cordon".into(),
        target_version: "0.4.1".parse().unwrap(),
        binaries: Vec::new(),
        parallel: 1,
        direction: UpgradeDirection::Upgrade,
        phase: ClusterUpgradePhase::UpgradingWorkers,
        registry_address: String::new(),
        allow_downgrade: false,
        nodes: vec![NodeUpgradeRecord {
            node_id: node.into(),
            address: String::new(),
            role: NodeRole::Worker,
            platform: None,
            from_version: None,
            phase: NodeUpgradePhase::Directed,
            since: None,
            directive_retry: None,
        }],
    }
}

/// #2106: an operator's cordon lives in the council, so it survives a
/// leader change, and neither leader places new work on the node. With a
/// second reason on it, clearing the operator's leaves the node cordoned;
/// clearing the last lets work back on.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn an_operator_cordon_survives_a_leader_change_and_outlasts_one_of_two_reasons() {
    use reliaburger::cluster::cordon::CordonReason;
    assert!(cluster_tests_enabled());

    let mut fixture = Fixture::new();
    let mut nodes = vec![fixture.start_node(330, vec![], true, None).await];
    for index in 331..333 {
        let seed = fixture.gossip(330);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    let all = [0, 1, 2];
    let (leader, [held, other]) = settled_roles(&nodes).await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;
    let held_name = nodes[held].name.clone();

    let response = write_through_leader(
        &nodes,
        &all,
        RaftRequest::Cordon {
            node_id: held_name.clone(),
            reason: CordonReason::Operator,
            set_by: "alice".into(),
            set_at_unix_ms: 1_797_674_400_000,
        },
    )
    .await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );

    // A daemon set goes on every node but the cordoned one.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("before-failover", "default"),
            spec: Box::new(daemonset_spec(600)),
        },
    )
    .await;
    wait_until("the daemon placed", Duration::from_secs(60), async || {
        placed_nodes(&nodes, &all, "before-failover").await.len() == 2
    })
    .await;
    assert!(
        !placed_nodes(&nodes, &all, "before-failover")
            .await
            .contains(&held_name)
    );

    // The leader dies; the new one reads the same record.
    kill(&nodes[leader]).await;
    let survivors = [held, other];
    let successor = wait_for_leader(&nodes, &survivors, Duration::from_secs(90)).await;
    assert!(
        nodes[successor]
            .council
            .desired_state()
            .await
            .cordons
            .holds(&held_name, CordonReason::Operator)
    );
    write_through_leader(
        &nodes,
        &survivors,
        RaftRequest::AppSpec {
            app_id: AppId::new("after-failover", "default"),
            spec: Box::new(daemonset_spec(600)),
        },
    )
    .await;
    wait_until(
        "the second daemon placed",
        Duration::from_secs(90),
        async || {
            !placed_nodes(&nodes, &survivors, "after-failover")
                .await
                .is_empty()
        },
    )
    .await;
    // A few passes later, still nothing on the cordoned node.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let placed = placed_nodes(&nodes, &survivors, "after-failover").await;
    assert_eq!(placed, BTreeSet::from([nodes[other].name.clone()]));

    // A second reason: a bun upgrade reaches the node.
    let response = write_through_leader(
        &nodes,
        &survivors,
        RaftRequest::UpgradeStart {
            state: Box::new(upgrade_holding(&held_name)),
            replaces: None,
        },
    )
    .await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );
    let response = write_through_leader(
        &nodes,
        &survivors,
        RaftRequest::Uncordon {
            node_id: held_name.clone(),
            reason: CordonReason::Operator,
        },
    )
    .await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );
    let leader_now = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
    let record = nodes[leader_now].council.desired_state().await.cordons;
    assert!(record.is_cordoned(&held_name), "the upgrade still holds it");
    assert!(!record.holds(&held_name, CordonReason::Operator));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !placed_nodes(&nodes, &survivors, "after-failover")
            .await
            .contains(&held_name)
    );

    // The last reason goes, and the daemon set reaches the node.
    write_through_leader(
        &nodes,
        &survivors,
        RaftRequest::UpgradeClear {
            upgrade_id: "up-cordon".into(),
        },
    )
    .await;
    wait_until(
        "the daemon placed on the uncordoned node",
        Duration::from_secs(60),
        async || {
            placed_nodes(&nodes, &survivors, "after-failover")
                .await
                .contains(&held_name)
        },
    )
    .await;
    fixture.root.cancel();
}

/// How many of `app`'s replicas the leader's reports show running, and on
/// which nodes.
async fn running_replicas(nodes: &[WiredNode], among: &[usize], app: &str) -> Vec<String> {
    let Some(state) = leader_state(nodes, among).await else {
        return Vec::new();
    };
    let mut running: Vec<String> = state
        .reports
        .iter()
        .flat_map(|(node, report)| {
            report
                .running_apps
                .iter()
                .filter(|instance| instance.app_name == app)
                .map(|_| node.0.clone())
                .collect::<Vec<_>>()
        })
        .collect();
    running.sort();
    running
}

/// #656: draining one node of three moves its replica of a three-replica
/// app to the other two, starting the replacement before it stops the old
/// one, so the app's committed placements never drop below three. The
/// drain reports the node drained and it stays cordoned; uncordoning it
/// lets new work back on.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn draining_one_node_of_three_moves_its_replica_and_uncordoning_takes_work_again() {
    use reliaburger::cluster::cordon::CordonReason;
    use reliaburger::cluster::drain::DrainPhase;
    assert!(cluster_tests_enabled());

    let mut fixture = Fixture::new();
    let mut nodes = vec![fixture.start_node(340, vec![], true, None).await];
    for index in 341..343 {
        let seed = fixture.gossip(340);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    let all = [0, 1, 2];
    let (_, [first, second]) = settled_roles(&nodes).await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;

    let web: reliaburger::config::app::AppSpec = toml::from_str(
        r#"
        script = "exec sleep 600"
        replicas = 3
        "#,
    )
    .unwrap();
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("web", "default"),
            spec: Box::new(web),
        },
    )
    .await;
    wait_until(
        "three web replicas running",
        Duration::from_secs(90),
        async || running_replicas(&nodes, &all, "web").await.len() == 3,
    )
    .await;

    // Drain a node that runs a replica and doesn't lead, so the leader
    // that plans the moves stays put.
    let running = running_replicas(&nodes, &all, "web").await;
    let drained = [first, second]
        .into_iter()
        .find(|index| running.contains(&nodes[*index].name))
        .expect("a non-leader runs a web replica");
    let drained_name = nodes[drained].name.clone();
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let response = write_through_leader(
        &nodes,
        &all,
        RaftRequest::DrainStart {
            node_id: drained_name.clone(),
            set_by: "alice".into(),
            started_at_unix_secs: started,
            timeout_secs: 600,
            force: false,
            move_volumes: false,
        },
    )
    .await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );

    // Surge, then stop: the committed placements never fall below three,
    // and once the drain is done none is on the drained node.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let mut surged = false;
    loop {
        let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
        let desired = nodes[leader].council.desired_state().await;
        let placements = desired
            .scheduling
            .get(&AppId::new("web", "default"))
            .cloned()
            .unwrap_or_default();
        assert!(placements.len() >= 3, "below the budget: {placements:?}");
        surged |= placements.len() > 3;
        let status = drain_status(&nodes[leader], &desired, &drained_name, started)
            .expect("the node is draining");
        if status.phase == DrainPhase::Drained {
            assert!(status.blocked.is_empty() && status.stopped.is_empty());
            assert!(
                placements.iter().all(|p| p.node_id.0 != drained_name),
                "{placements:?}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the drain didn't finish: {status:?}"
        );
        // Often: the leader acts on news at once (#3374), so the surge can
        // be over a fifth of a second after it began.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        surged,
        "the replacement started before the old replica stopped"
    );
    wait_until(
        "three web replicas running off the drained node",
        Duration::from_secs(90),
        async || {
            let running = running_replicas(&nodes, &all, "web").await;
            running.len() == 3 && !running.contains(&drained_name)
        },
    )
    .await;

    // Drained, the node stays cordoned: a daemon set skips it.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("ship", "default"),
            spec: Box::new(daemonset_spec(600)),
        },
    )
    .await;
    wait_until("the daemon placed", Duration::from_secs(60), async || {
        placed_nodes(&nodes, &all, "ship").await.len() == 2
    })
    .await;
    assert!(
        !placed_nodes(&nodes, &all, "ship")
            .await
            .contains(&drained_name)
    );

    // Uncordon, in one entry: the drain ends, its mark goes and the
    // daemon set reaches the node.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::Uncordon {
            node_id: drained_name.clone(),
            reason: CordonReason::Operator,
        },
    )
    .await;
    let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    let desired = nodes[leader].council.desired_state().await;
    assert!(!desired.cordons.holds(&drained_name, CordonReason::Drain));
    assert!(desired.drains.is_empty());
    wait_until(
        "the daemon placed on the uncordoned node",
        Duration::from_secs(60),
        async || {
            placed_nodes(&nodes, &all, "ship")
                .await
                .contains(&drained_name)
        },
    )
    .await;
    fixture.root.cancel();
}

/// #3227: `pinned` needs a label only the drained node has, so no other
/// node can take its replica; `web` runs anywhere. The first forced drain
/// finds nothing waiting (the scheduler's verdict comes a pass later) and
/// stops nothing. Forced again once `pinned` waits, it stops exactly that
/// replica: the app runs with none, on purpose, and isn't unschedulable.
/// `web` still moves, replacement first, and never drops below three.
/// Uncordoning starts `pinned` on the node again.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_forced_drain_stops_the_replica_no_other_node_can_take_and_moves_the_rest() {
    use reliaburger::cluster::cordon::CordonReason;
    use reliaburger::cluster::drain::{Blocker, DrainPhase};
    use reliaburger::meat::types::UnplacedReason;
    assert!(cluster_tests_enabled());

    const RACKS: [&str; 3] = ["a", "b", "c"];
    let mut fixture = Fixture::new();
    let mut nodes = Vec::new();
    for (offset, rack) in RACKS.into_iter().enumerate() {
        let seeds = match offset {
            0 => vec![],
            _ => vec![fixture.gossip(380)],
        };
        let placement = NodePlacement {
            labels: BTreeMap::from([("rack".to_string(), rack.to_string())]),
            ..NodePlacement::default()
        };
        nodes.push(
            fixture
                .start_node_with(380 + offset, seeds, true, None, placement)
                .await,
        );
    }
    let all = [0, 1, 2];
    // Drain a node that doesn't lead, so the leader that plans stays put.
    let (_, [drained, _]) = settled_roles(&nodes).await;
    let drained_name = nodes[drained].name.clone();
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;

    let pinned_id = AppId::new("pinned", "default");
    let web_id = AppId::new("web", "default");
    let pinned: reliaburger::config::app::AppSpec = toml::from_str(&format!(
        "script = \"exec sleep 600\"\nreplicas = 1\n[placement]\nrequired = [\"rack={}\"]\n",
        RACKS[drained]
    ))
    .unwrap();
    let web: reliaburger::config::app::AppSpec =
        toml::from_str("script = \"exec sleep 600\"\nreplicas = 3\n").unwrap();
    for (app_id, spec) in [(&pinned_id, pinned), (&web_id, web)] {
        write_through_leader(
            &nodes,
            &all,
            RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(spec),
            },
        )
        .await;
    }
    wait_until(
        "pinned and a web replica running on the node to drain",
        Duration::from_secs(90),
        async || {
            running_replicas(&nodes, &all, "pinned").await == [drained_name.clone()]
                && running_replicas(&nodes, &all, "web").await.len() == 3
        },
    )
    .await;
    assert!(
        running_replicas(&nodes, &all, "web")
            .await
            .contains(&drained_name),
        "web spreads one replica to each node"
    );

    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let force = |started: u64| RaftRequest::DrainStart {
        node_id: drained_name.clone(),
        set_by: "alice".into(),
        started_at_unix_secs: started,
        timeout_secs: 600,
        force: true,
        move_volumes: false,
    };
    // The drain on the leader, with the committed placements of both apps.
    let look = async |started: u64| {
        let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
        let desired = nodes[leader].council.desired_state().await;
        let status = drain_status(&nodes[leader], &desired, &drained_name, started)
            .expect("the node is draining");
        let placed = |app: &AppId| desired.scheduling.get(app).cloned().unwrap_or_default();
        let short = desired.unschedulable.contains_key(&pinned_id);
        (status, placed(&pinned_id), placed(&web_id), short)
    };

    // The first forced drain: nothing waits yet, so nothing is stopped,
    // and a pass later the replica is listed as waiting, still placed.
    let first = now();
    let response = write_through_leader(&nodes, &all, force(first)).await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let (status, pinned_placed, web_placed, _) = look(first).await;
        assert!(status.stopped.is_empty(), "{status:?}");
        assert_eq!(pinned_placed.len(), 1, "{pinned_placed:?}");
        assert!(web_placed.len() >= 3, "below the budget: {web_placed:?}");
        if let [waiting] = status.waiting.as_slice() {
            assert_eq!((&waiting.app, waiting.ordinal), (&pinned_id, 0));
            assert_eq!(waiting.reason, UnplacedReason::NoLabelMatch.into());
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pinned never came to wait: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Forced again: exactly pinned's replica stops, and web moves.
    let second = now();
    let response = write_through_leader(&nodes, &all, force(second)).await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let (status, pinned_placed, web_placed, short) = look(second).await;
        assert!(web_placed.len() >= 3, "below the budget: {web_placed:?}");
        let [stop] = status.stopped.as_slice() else {
            panic!("one forced stop, pinned's: {status:?}");
        };
        assert_eq!((&stop.app, stop.ordinal), (&pinned_id, 0));
        assert_eq!(stop.blocker, Blocker::NoNode);
        assert_eq!(stop.reason, Some(UnplacedReason::NoLabelMatch));
        assert!(status.waiting.is_empty(), "{status:?}");
        if status.phase == DrainPhase::Drained {
            assert!(pinned_placed.is_empty(), "{pinned_placed:?}");
            assert!(!short, "short on purpose isn't unschedulable");
            assert_eq!(web_placed.len(), 3, "{web_placed:?}");
            assert!(
                web_placed.iter().all(|p| p.node_id.0 != drained_name),
                "{web_placed:?}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the drain didn't finish: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    wait_until(
        "pinned stopped and three web replicas off the drained node",
        Duration::from_secs(90),
        async || {
            let web = running_replicas(&nodes, &all, "web").await;
            running_replicas(&nodes, &all, "pinned").await.is_empty()
                && web.len() == 3
                && !web.contains(&drained_name)
        },
    )
    .await;

    // Uncordon: pinned gets its replica back, where its label is.
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::Uncordon {
            node_id: drained_name.clone(),
            reason: CordonReason::Operator,
        },
    )
    .await;
    wait_until(
        "pinned running on the uncordoned node again",
        Duration::from_secs(90),
        async || running_replicas(&nodes, &all, "pinned").await == [drained_name.clone()],
    )
    .await;
    fixture.root.cancel();
}

/// What `relish agent timeline` reads from `node` for the last hour: the
/// cluster's events and audit log, merged as the command merges them.
/// `bearer` is `None` on a cluster with no API tokens.
async fn cluster_timeline(
    node: &WiredNode,
    bearer: Option<&str>,
) -> Vec<reliaburger::relish::agent::timeline::TimelineEntry> {
    use reliaburger::relish::agent::timeline;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let scope = timeline::Scope {
        window: timeline::Window {
            since: now - 3_600,
            until: now + 60,
        },
        app: None,
        namespace: None,
        limit: 500,
    };
    let client = reliaburger::relish::client::BunClient::new_with_token(
        &format!("http://127.0.0.1:{}", node.api_port),
        bearer,
    );
    let inputs = timeline::collect(&client, &scope).await;
    assert!(
        inputs.events.is_ok(),
        "{} can't decode the cluster's events: {:?}",
        node.name,
        inputs.events.as_ref().err()
    );
    timeline::timeline(inputs, &scope).data.entries
}

/// How many of `entries` are `drain` events recording `change` for `node`.
fn drain_changes(
    entries: &[reliaburger::relish::agent::timeline::TimelineEntry],
    node: &str,
    change: &str,
) -> usize {
    entries
        .iter()
        .filter(|entry| entry.kind == "drain")
        .filter(|entry| entry.details.get("change").map(String::as_str) == Some(change))
        .filter(|entry| entry.message.lines().join(" ").contains(node))
        .count()
}

/// How many of `entries` are decisions under `rule` about `app`.
fn decisions_about(
    entries: &[reliaburger::relish::agent::timeline::TimelineEntry],
    rule: &str,
    app: &str,
) -> usize {
    entries
        .iter()
        .filter(|entry| entry.rule.as_deref() == Some(rule))
        .filter(|entry| entry.app.as_deref() == Some(app))
        .count()
}

/// POST to one of `node`'s maintenance routes as `bearer`, expecting 200.
async fn post_node_route(node: &WiredNode, bearer: &str, path: &str, body: &str) {
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}{path}", node.api_port))
        .bearer_auth(bearer)
        .header("content-type", "application/json")
        .body(body.to_string())
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .unwrap_or_else(|error| panic!("{path} on {}: {error}", node.name));
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "{path} on {}: {status} {text}",
        node.name
    );
}

/// #659: a drain on three real nodes, read back the way `relish agent
/// timeline` reads it. The request is audited; the leader's loop records
/// one `started`, the move of the app that can move and the block of the
/// one that can't; nothing says "drained" while the blocked replica is
/// there. `--force` records the stop, never a move, and then exactly one
/// `drained`. Uncordon records exactly one `ended`. A follower decodes the
/// new `drain` kind from its peers.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_drain_reads_back_in_the_timeline_from_its_request_to_its_end() {
    assert!(cluster_tests_enabled());
    let operator = reliaburger::sesame::token::create_token(
        "alice",
        reliaburger::sesame::types::ApiRole::Admin,
        Default::default(),
        None,
    )
    .unwrap();
    let bearer = operator.plaintext.as_str();
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(360, vec![], true, Some(operator.token.clone()))
            .await,
    ];
    for index in 361..363 {
        let seed = fixture.gossip(360);
        nodes.push(
            fixture
                .start_node(index, vec![seed], true, Some(operator.token.clone()))
                .await,
        );
    }
    let all = [0, 1, 2];
    let (_, followers) = settled_roles(&nodes).await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;

    // web can restart anywhere. db keeps a managed volume, so a drain
    // blocks on it; written straight to the council, since validation
    // refuses a volume on a script app and the drain only reads the spec.
    let web: reliaburger::config::app::AppSpec =
        toml::from_str("script = \"exec sleep 600\"\nreplicas = 3\n").unwrap();
    let db: reliaburger::config::app::AppSpec =
        toml::from_str("script = \"exec sleep 600\"\n[[volumes]]\npath = \"/data\"\n").unwrap();
    for (name, spec) in [("web", web), ("db", db)] {
        write_through_leader(
            &nodes,
            &all,
            RaftRequest::AppSpec {
                app_id: AppId::new(name, "default"),
                spec: Box::new(spec),
            },
        )
        .await;
    }
    wait_until(
        "three web replicas running",
        Duration::from_secs(90),
        async || running_replicas(&nodes, &all, "web").await.len() == 3,
    )
    .await;
    wait_until("db placed", Duration::from_secs(60), async || {
        placed_nodes(&nodes, &all, "db").await.len() == 1
    })
    .await;
    // Drain the node that holds db, so the drain meets both kinds of work.
    let drained_name = placed_nodes(&nodes, &all, "db")
        .await
        .into_iter()
        .next()
        .unwrap();
    assert!(
        placed_nodes(&nodes, &all, "web")
            .await
            .contains(&drained_name),
        "web runs on every node"
    );
    // Read the timeline through a follower, so it comes through the
    // cluster fan-out; the first request goes straight to the leader.
    let asked = &nodes[followers[0]];
    let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;

    post_node_route(
        &nodes[leader],
        bearer,
        &format!("/v1/nodes/{drained_name}/drain"),
        r#"{"timeout_secs": 600}"#,
    )
    .await;
    wait_until(
        "web's move and db's block in the timeline",
        Duration::from_secs(120),
        async || {
            let entries = cluster_timeline(asked, Some(bearer)).await;
            decisions_about(&entries, "placement.drain_moved", "web") >= 1
                && decisions_about(&entries, "placement.drain_blocked", "db") >= 1
        },
    )
    .await;
    let entries = cluster_timeline(asked, Some(bearer)).await;
    assert_eq!(drain_changes(&entries, &drained_name, "started"), 1);
    let requests: Vec<_> = entries
        .iter()
        .filter(|entry| entry.action.as_deref() == Some("node.drain_started"))
        .collect();
    assert_eq!(requests.len(), 1, "one audited request: {requests:?}");
    assert_eq!(requests[0].details["target_node"], drained_name);
    assert!(
        requests[0].message.lines().join(" ").contains("by alice"),
        "{:?}",
        requests[0].message
    );
    assert_eq!(decisions_about(&entries, "placement.drain_moved", "web"), 1);
    assert_eq!(
        decisions_about(&entries, "placement.drain_blocked", "db"),
        1
    );
    assert_eq!(decisions_about(&entries, "placement.drain_moved", "db"), 0);
    assert_eq!(
        drain_changes(&entries, &drained_name, "drained"),
        0,
        "db still blocks it"
    );
    assert!(
        !placed_nodes(&nodes, &all, "web")
            .await
            .contains(&drained_name)
    );

    // Forced: db is stopped where it is, recorded as that, and the node is
    // drained, said once. This request goes to the follower, which forwards
    // it: both nodes audit what they handled, and both lines name the node.
    post_node_route(
        asked,
        bearer,
        &format!("/v1/nodes/{drained_name}/drain"),
        r#"{"timeout_secs": 600, "force": true}"#,
    )
    .await;
    wait_until(
        "the node drained in the timeline",
        Duration::from_secs(120),
        async || {
            let entries = cluster_timeline(asked, Some(bearer)).await;
            drain_changes(&entries, &drained_name, "drained") >= 1
        },
    )
    .await;

    post_node_route(
        asked,
        bearer,
        &format!("/v1/nodes/{drained_name}/uncordon"),
        "",
    )
    .await;
    wait_until(
        "the drain's end in the timeline",
        Duration::from_secs(60),
        async || {
            let entries = cluster_timeline(asked, Some(bearer)).await;
            drain_changes(&entries, &drained_name, "ended") >= 1
        },
    )
    .await;
    // A few more ticks of the leader's loop, so anything said twice shows.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let entries = cluster_timeline(asked, Some(bearer)).await;
    // The forced request starts the drain again, so two starts in all.
    assert_eq!(drain_changes(&entries, &drained_name, "started"), 2);
    assert_eq!(decisions_about(&entries, "placement.drain_forced", "db"), 1);
    assert_eq!(decisions_about(&entries, "placement.drain_moved", "db"), 0);
    assert_eq!(drain_changes(&entries, &drained_name, "drained"), 1);
    assert_eq!(drain_changes(&entries, &drained_name, "ended"), 1);
    assert_eq!(decisions_about(&entries, "placement.drain_moved", "web"), 1);
    assert_eq!(
        decisions_about(&entries, "placement.drain_blocked", "db"),
        1
    );
    let requests: Vec<String> = entries
        .iter()
        .filter(|entry| entry.action.as_deref() == Some("node.drain_started"))
        .map(|entry| entry.message.lines().join(" "))
        .collect();
    assert_eq!(requests.len(), 3, "{requests:?}");
    for request in &requests {
        assert!(
            request.starts_with(&format!("node.drain_started {drained_name} by alice")),
            "{request}"
        );
    }
    // The bug an integration run found: uncordon the moment the API says
    // "drained", before the leader's loop has ticked. The timeline still
    // records the node drained, once, and an end that says so, never one
    // that claims work was left.
    let second = placed_nodes(&nodes, &all, "web")
        .await
        .into_iter()
        .find(|node| *node != drained_name)
        .expect("web runs on another node");
    post_node_route(
        asked,
        bearer,
        &format!("/v1/nodes/{second}/drain"),
        r#"{"timeout_secs": 600}"#,
    )
    .await;
    // Poll the status as the API's route works it out (these nodes have
    // no task executor, so the route itself can't vouch for job chunks),
    // every 100 ms, far inside the loop's two-second tick.
    let poll_deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        let desired = nodes[leader].council.desired_state().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let status = drain_status(&nodes[leader], &desired, &second, now);
        if status
            .as_ref()
            .is_some_and(|status| status.phase == reliaburger::cluster::drain::DrainPhase::Drained)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < poll_deadline,
            "{second} never drained: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    post_node_route(
        &nodes[leader],
        bearer,
        &format!("/v1/nodes/{second}/uncordon"),
        "",
    )
    .await;
    wait_until(
        "the second drain's end in the timeline",
        Duration::from_secs(60),
        async || {
            let entries = cluster_timeline(asked, Some(bearer)).await;
            drain_changes(&entries, &second, "ended") >= 1
        },
    )
    .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let entries = cluster_timeline(asked, Some(bearer)).await;
    assert_eq!(drain_changes(&entries, &second, "drained"), 1);
    assert_eq!(drain_changes(&entries, &second, "ended"), 1);
    let ended: Vec<String> = entries
        .iter()
        .filter(|entry| entry.kind == "drain")
        .filter(|entry| entry.details.get("change").map(String::as_str) == Some("ended"))
        .map(|entry| entry.message.lines().join(" "))
        .filter(|message| message.contains(&second))
        .collect();
    assert_eq!(
        ended,
        [format!("drain of {second} ended: the node was drained")]
    );
    let entries = cluster_timeline(asked, Some(bearer)).await;
    // As `-o json` prints them: the kind is a word a reader can match.
    let json = serde_json::to_value(&entries).unwrap();
    assert!(
        json.as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["kind"] == "drain" && entry["details"]["change"] == "ended"),
        "{json}"
    );
    fixture.root.cancel();
}

/// A two-replica app with no budget to spare whose `tcp` health check
/// probes `check_port`, a listener the test opens and closes. An instance
/// that has passed once stays serving for a long run of failures, so with
/// the listener closed the old replicas keep serving and a new one never
/// starts to.
fn drain_budget_spec(check_port: u16) -> reliaburger::config::app::AppSpec {
    toml::from_str(&format!(
        r#"
        script = "exec sleep 600"
        replicas = 2
        [health]
        protocol = "tcp"
        port = {check_port}
        interval = 1
        timeout = 1
        threshold_healthy = 1
        threshold_unhealthy = 100000
        startup_timeout = 600
        [deploy]
        max_unavailable = 0
        "#
    ))
    .unwrap()
}

/// The review of #3090 (H1): a leader killed mid-drain hands the drain to
/// one that hasn't heard from the drained node yet. That leader must not
/// take the drained node's replica for one that has stopped serving: it
/// keeps it until a replacement serves, so the app never has fewer serving
/// replicas than its budget allows. Once the replacements can serve, the
/// drain finishes under the new leader, and the drained node's own report
/// shows the replica gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_leader_killed_mid_drain_keeps_the_drained_replica_until_a_replacement_serves() {
    use reliaburger::cluster::drain::DrainPhase;
    assert!(cluster_tests_enabled());
    // The test drops and binds this port again (#3030). Leased before the
    // cluster starts (#3141): a lease's free-port check binds the port, and
    // on macOS a workload the nodes spawn meanwhile can inherit that socket
    // and keep the port for its life (#2597), so the test's own bind fails
    // with "Address already in use".
    let check_port = bun_process::reserve_port_block(1);

    let mut fixture = Fixture::new();
    let mut nodes = vec![fixture.start_node(350, vec![], true, None).await];
    for index in 351..353 {
        let seed = fixture.gossip(350);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    let all = [0, 1, 2];
    let (leader, [first, second]) = settled_roles(&nodes).await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;

    let listener = std::net::TcpListener::bind(("127.0.0.1", check_port)).unwrap();
    let web = AppId::new("web", "default");
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(drain_budget_spec(check_port)),
        },
    )
    .await;
    wait_until(
        "two web replicas serving",
        Duration::from_secs(90),
        async || serving_replicas(&nodes, &all, "web").await.len() == 2,
    )
    .await;
    // From here a new replica never serves, and the old ones keep serving.
    drop(listener);

    let running = serving_replicas(&nodes, &all, "web").await;
    let drained = [first, second]
        .into_iter()
        .find(|index| running.contains(&nodes[*index].name))
        .expect("a non-leader runs a web replica");
    let drained_name = nodes[drained].name.clone();
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::DrainStart {
            node_id: drained_name.clone(),
            set_by: "alice".into(),
            started_at_unix_secs: started,
            timeout_secs: 600,
            force: false,
            move_volumes: false,
        },
    )
    .await;
    wait_until("the surge committed", Duration::from_secs(30), async || {
        let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
        let desired = nodes[leader].council.desired_state().await;
        desired.scheduling.get(&web).is_some_and(|p| p.len() > 2)
    })
    .await;
    // #659: the leader's loop recorded the drain starting, once.
    wait_until(
        "the drain's start in the timeline",
        Duration::from_secs(30),
        async || {
            let entries = cluster_timeline(&nodes[leader], None).await;
            drain_changes(&entries, &drained_name, "started") == 1
        },
    )
    .await;

    kill(&nodes[leader]).await;
    let survivors: Vec<usize> = all.iter().copied().filter(|&i| i != leader).collect();
    wait_for_leader(&nodes, &survivors, Duration::from_secs(60)).await;

    // The replacements can't serve, so for as long as we watch, the drained
    // node's replica stays committed and keeps running there.
    let watch_until = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < watch_until {
        let leader = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
        let desired = nodes[leader].council.desired_state().await;
        let placements = desired.scheduling.get(&web).cloned().unwrap_or_default();
        assert!(
            placements.iter().any(|p| p.node_id.0 == drained_name),
            "the drained replica was dropped before a replacement served \
             (leader {}): {placements:?}",
            nodes[leader].name
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        serving_replicas(&nodes, &survivors, "web")
            .await
            .contains(&drained_name),
        "the drained node still serves its replica"
    );

    // The replacements can serve: the drain finishes under the new leader,
    // and the drained node reports the replica gone.
    let listener = std::net::TcpListener::bind(("127.0.0.1", check_port)).unwrap();
    wait_until("the drain finishes", Duration::from_secs(120), async || {
        let Some(leader) = leader_of(&nodes, &survivors).await else {
            return false;
        };
        let desired = nodes[leader].council.desired_state().await;
        drain_status(&nodes[leader], &desired, &drained_name, started)
            .is_some_and(|status| status.phase == DrainPhase::Drained)
    })
    .await;
    assert!(
        !serving_replicas(&nodes, &survivors, "web")
            .await
            .contains(&drained_name)
    );
    // #659: the new leader started from what it found, so it doesn't
    // announce the drain's start again (the old leader's event went with
    // its ring), and it says "drained" once.
    wait_until(
        "the node drained in the timeline",
        Duration::from_secs(60),
        async || {
            let entries = cluster_timeline(&nodes[survivors[0]], None).await;
            drain_changes(&entries, &drained_name, "drained") >= 1
        },
    )
    .await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    let entries = cluster_timeline(&nodes[survivors[0]], None).await;
    assert_eq!(drain_changes(&entries, &drained_name, "started"), 0);
    assert_eq!(drain_changes(&entries, &drained_name, "drained"), 1);
    drop(listener);
    fixture.root.cancel();
}

/// A two-replica app that rolls stop-first with one replica to spare
/// (`max_surge = 0`, `max_unavailable = 1`), health-checked like
/// [`drain_budget_spec`] on `check_port`. `seconds` tells its versions
/// apart.
fn shared_budget_spec(check_port: u16, seconds: u32) -> reliaburger::config::app::AppSpec {
    toml::from_str(&format!(
        r#"
        script = "exec sleep {seconds}"
        replicas = 2
        [health]
        protocol = "tcp"
        port = {check_port}
        interval = 1
        timeout = 1
        threshold_healthy = 1
        threshold_unhealthy = 100000
        startup_timeout = 600
        [deploy]
        max_surge = 0
        max_unavailable = 1
        "#
    ))
    .unwrap()
}

/// How many `app` instances the nodes in `among` run themselves, by each
/// node's own agent: the ground truth, whatever a leader has heard.
async fn running_instances(nodes: &[WiredNode], among: &[usize], app: &str) -> usize {
    let mut running = 0;
    for &index in among {
        running += instances_of(&nodes[index], app)
            .await
            .iter()
            .filter(|(_, state, _, _)| state == "ready")
            .count();
    }
    running
}

/// #3098: a drain and a rolling deploy spend one `max_unavailable`.
///
/// Four nodes, three of them voters; the leader is cordoned so it holds no
/// replica and can be killed without taking one down. A two-replica app that may have one
/// replica down runs on two followers. Its health check is then closed, so
/// no new instance comes up: whatever the rollout or the drain stops stays
/// down. One follower is drained, and once its replacement is placed a new
/// version is applied, so the rollout and the drain reach for the budget
/// in the same leader ticks. Through all of it at least one instance runs
/// and the council's steps never spend more than one. With `kill_leader`,
/// the leader dies once a step is in flight, and the next leader carries
/// on from the council's record. When the check opens again, the drain
/// finishes, the rollout completes on the new version, and no step is left.
async fn drain_beside_a_slow_rollout(first: usize, kill_leader: bool) {
    use reliaburger::cluster::cordon::CordonReason;
    use reliaburger::cluster::drain::DrainPhase;
    use reliaburger::meat::deploy_types::{RolloutOutcome, rollout_fingerprint};
    assert!(cluster_tests_enabled());

    let mut fixture = Fixture::new();
    let mut nodes = vec![fixture.start_node(first, vec![], true, None).await];
    for index in first + 1..first + 4 {
        let seed = fixture.gossip(first);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    let all = [0, 1, 2, 3];
    // Three of the four become voters; the fourth stays a worker.
    wait_until(
        "three settled voters among four nodes",
        Duration::from_secs(90),
        async || {
            let Some(leader) = leader_of(&nodes, &all).await else {
                return false;
            };
            let ids = nodes[leader].voter_ids();
            let voters: Vec<usize> = all
                .iter()
                .copied()
                .filter(|&index| ids.contains(&nodes[index].raft_id))
                .collect();
            voters.len() == 3
                && settled_voters(&pick(&nodes, &voters)).is_some_and(|ids| ids.len() == 3)
        },
    )
    .await;
    let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    let followers: Vec<usize> = all.iter().copied().filter(|&i| i != leader).collect();
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 4)
        },
    )
    .await;
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::Cordon {
            node_id: nodes[leader].name.clone(),
            reason: CordonReason::Operator,
            set_by: "alice".into(),
            set_at_unix_ms: 1_797_674_400_000,
        },
    )
    .await;

    // Leased: the test drops and binds this port again (#3030).
    let check_port = bun_process::reserve_port_block(1);
    let listener = std::net::TcpListener::bind(("127.0.0.1", check_port)).unwrap();
    let web = AppId::new("web", "default");
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(shared_budget_spec(check_port, 600)),
        },
    )
    .await;
    // Serving, and recorded as rolled out: only then is the next version
    // gated by the budget.
    wait_until(
        "two web replicas serving and released",
        Duration::from_secs(120),
        async || {
            let Some(leader) = leader_of(&nodes, &all).await else {
                return false;
            };
            let desired = nodes[leader].council.desired_state().await;
            serving_replicas(&nodes, &all, "web").await.len() == 2
                && desired
                    .rollouts
                    .get(&web)
                    .is_some_and(|rollouts| rollouts.last_released().is_some())
        },
    )
    .await;
    assert!(
        !serving_replicas(&nodes, &all, "web")
            .await
            .contains(&nodes[leader].name),
        "the cordoned leader holds no replica"
    );
    // From here a new instance never serves, and the old ones keep serving.
    drop(listener);

    let serving = serving_replicas(&nodes, &all, "web").await;
    let drained = followers
        .iter()
        .copied()
        .find(|index| serving.contains(&nodes[*index].name))
        .expect("a follower runs a web replica");
    let drained_name = nodes[drained].name.clone();
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::DrainStart {
            node_id: drained_name.clone(),
            set_by: "alice".into(),
            started_at_unix_secs: started,
            timeout_secs: 600,
            force: false,
            move_volumes: false,
        },
    )
    .await;
    // The surge alone isn't enough to look for. The leader acts on news at
    // once (#3374), and the budget lets the old replica leave before the new
    // one serves, so three placements may last a quarter of a second. The
    // drain's step stays until the replacement serves.
    wait_until(
        "the drain's surge or step committed",
        Duration::from_secs(30),
        async || {
            let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
            let desired = nodes[leader].council.desired_state().await;
            let surged = desired.scheduling.get(&web).is_some_and(|p| p.len() > 2);
            let stepped = desired
                .rollouts
                .get(&web)
                .is_some_and(|rollouts| !rollouts.relocating.is_empty());
            surged || stepped
        },
    )
    .await;
    let next = shared_budget_spec(check_port, 601);
    let next_fingerprint = rollout_fingerprint(&next);
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(next),
        },
    )
    .await;

    // One sample: at least one instance runs, and the steps in the
    // council spend at most the one replica, or stop nothing more than is
    // down already. Answers what they spend.
    let sample = async |among: &[usize]| -> u32 {
        let running = running_instances(&nodes, among, "web").await;
        assert!(
            running >= 1,
            "nothing of web runs: the budget was spent twice"
        );
        let Some(leader) = leader_of(&nodes, among).await else {
            return 0;
        };
        let desired = nodes[leader].council.desired_state().await;
        let Some(rollouts) = desired.rollouts.get(&web) else {
            return 0;
        };
        let spent = rollouts.unavailable_in_flight();
        // One rollout step may go past the budget, alone, on a node whose
        // replica is down already: here the drain's replacement, which
        // can't pass its check. Never on a node that was serving.
        let rolling: Vec<&str> = rollouts
            .active
            .iter()
            .flat_map(|active| active.in_flight())
            .map(|step| step.node.as_str())
            .collect();
        let relocating: u32 = rollouts.relocating.iter().map(|s| s.unavailable).sum();
        let only_what_is_down =
            rolling.len() == 1 && !serving.iter().any(|node| node.as_str() == rolling[0]);
        assert!(
            spent <= 1 || (relocating <= 1 && only_what_is_down),
            "the steps spend {spent} of 1: {rollouts:#?}"
        );
        spent
    };

    // The rollout or the drain takes the one replica the budget allows.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while sample(&all).await == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "neither the rollout nor the drain took a step"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let survivors: Vec<usize> = if kill_leader {
        kill(&nodes[leader]).await;
        let survivors = followers.clone();
        wait_for_leader(&nodes, &survivors, Duration::from_secs(60)).await;
        survivors
    } else {
        all.to_vec()
    };

    // No new instance can serve, so nothing more may stop, for as long as
    // we watch.
    let watch_until = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < watch_until {
        sample(&survivors).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The check opens: the drain finishes, the rollout completes on the
    // new version, and every step is released.
    let listener = std::net::TcpListener::bind(("127.0.0.1", check_port)).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    loop {
        sample(&survivors).await;
        let done = match leader_of(&nodes, &survivors).await {
            None => false,
            Some(leader) => {
                let desired = nodes[leader].council.desired_state().await;
                let drained_now = drain_status(&nodes[leader], &desired, &drained_name, started)
                    .is_some_and(|status| status.phase == DrainPhase::Drained);
                let rolled = desired.rollouts.get(&web).is_some_and(|rollouts| {
                    rollouts.active.is_none()
                        && rollouts.relocating.is_empty()
                        && rollouts.history.last().is_some_and(|ended| {
                            ended.outcome == RolloutOutcome::Completed
                                && ended.fingerprint == next_fingerprint
                        })
                });
                drained_now && rolled
            }
        };
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the drain and the rollout didn't both finish"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let serving = serving_replicas(&nodes, &survivors, "web").await;
    assert_eq!(serving.len(), 2, "{serving:?}");
    assert!(!serving.contains(&drained_name), "{serving:?}");
    drop(listener);
    fixture.root.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_drain_and_a_rolling_deploy_spend_one_availability_budget() {
    drain_beside_a_slow_rollout(360, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_leader_killed_mid_drain_and_rollout_does_not_spend_the_budget_twice() {
    drain_beside_a_slow_rollout(370, true).await;
}

const OS_FROM: &str = "2026.41.0";
const OS_TARGET: &str = "2026.42.0";

/// A fake appliance fleet for the OS rollout (#661): a node stages the
/// target when told to and reports it straight away, healthy and blessed,
/// as if its reboot took no time. The slot, sysupdate and the reboot itself
/// are QEMU's to test (`image/tests/os-update.sh`); this drives the leader's
/// drain, order and uncordon on a real cluster. Each node that stages
/// records where the cluster had `web` placed at that moment.
#[derive(Clone)]
struct FakeOsFleet {
    council: Arc<reliaburger::council::CouncilNode>,
    staged: Arc<std::sync::Mutex<Vec<Staged>>>,
}

/// A node told to stage, and the nodes `web` was placed on then.
type Staged = (String, Vec<String>);

impl reliaburger::os::rollout::OsControl for FakeOsFleet {
    async fn probe(&self, address: &str) -> Option<reliaburger::os::rollout::OsProbe> {
        let staged = self
            .staged
            .lock()
            .unwrap()
            .iter()
            .any(|(node, _)| node == address);
        Some(reliaburger::os::rollout::OsProbe {
            os_version: Some(if staged { OS_TARGET } else { OS_FROM }.to_string()),
            healthy: true,
            update: reliaburger::os::rollout::OsUpdateState::Idle,
            trial: false,
        })
    }

    async fn direct_stage(
        &self,
        address: &str,
        _directive: &reliaburger::os::rollout::OsDirective,
    ) -> Result<(), reliaburger::os::rollout::DirectiveError> {
        let desired = self.council.desired_state().await;
        let web: Vec<String> = desired
            .scheduling
            .get(&AppId::new("web", "default"))
            .map(|placements| placements.iter().map(|p| p.node_id.0.clone()).collect())
            .unwrap_or_default();
        self.staged.lock().unwrap().push((address.to_string(), web));
        Ok(())
    }
}

/// #661: an OS rollout of three nodes drains each through the drain
/// planner before it reboots it. Each node is drained under the rollout's
/// own name, `web` never has fewer than its two committed replicas, no node
/// is told to update while it still holds a `web` replica, and the nodes go
/// one at a time, the leader last. Once each is back on the target, the
/// rollout ends its drain and uncordons it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn an_os_rollout_drains_each_node_before_its_reboot_and_uncordons_it_after() {
    use reliaburger::os::rollout::{OsNodePhase, OsRolloutPhase};
    assert!(cluster_tests_enabled());

    // An operator's token, so the timeline can be read back at the end as
    // `relish agent timeline` reads it.
    let operator = reliaburger::sesame::token::create_token(
        "alice",
        reliaburger::sesame::types::ApiRole::Admin,
        Default::default(),
        None,
    )
    .unwrap();
    let bearer = operator.plaintext.as_str();
    let mut fixture = Fixture::new();
    // Each runs a task-array node, as bun does: the rollout waits on the
    // leader's live job-chunk count, and a node that never answers the
    // task sync would stall it.
    let with_tasks = || NodePlacement {
        task_arrays: true,
        ..NodePlacement::default()
    };
    let mut nodes = vec![
        fixture
            .start_node_with(
                360,
                vec![],
                true,
                Some(operator.token.clone()),
                with_tasks(),
            )
            .await,
    ];
    for index in 361..363 {
        let seed = fixture.gossip(360);
        nodes.push(
            fixture
                .start_node_with(
                    index,
                    vec![seed],
                    true,
                    Some(operator.token.clone()),
                    with_tasks(),
                )
                .await,
        );
    }
    let all = [0, 1, 2];
    let (leader, _) = settled_roles(&nodes).await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;

    let web: reliaburger::config::app::AppSpec = toml::from_str(
        r#"
        script = "exec sleep 600"
        replicas = 2
        "#,
    )
    .unwrap();
    write_through_leader(
        &nodes,
        &all,
        RaftRequest::AppSpec {
            app_id: AppId::new("web", "default"),
            spec: Box::new(web),
        },
    )
    .await;
    wait_until(
        "two web replicas running",
        Duration::from_secs(90),
        async || running_replicas(&nodes, &all, "web").await.len() == 2,
    )
    .await;

    // Every node runs the leader's loop, as bun does; only the leader acts.
    let staged = Arc::new(std::sync::Mutex::new(Vec::new()));
    for node in &nodes {
        tokio::spawn(reliaburger::os::rollout::run_rollout(
            node.council.clone(),
            FakeOsFleet {
                council: node.council.clone(),
                staged: staged.clone(),
            },
            node.name.clone(),
            reliaburger::os::rollout::LeaderViews {
                membership_rx: node.membership_rx.clone(),
                aggregated_rx: node.aggregated_rx.clone(),
                task_arrays: node.task_arrays.clone(),
                known_members: node.known_members.clone(),
            },
            fixture.root.child_token(),
        ));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rollout = reliaburger::os::rollout::plan(
        "os-test",
        OS_TARGET,
        "https://example/os-channel.json",
        &nodes[leader].name,
        nodes
            .iter()
            .map(|node| (node.name.clone(), node.name.clone(), true, OS_FROM.into()))
            .collect(),
        now,
    );
    let order: Vec<String> = rollout.nodes.iter().map(|n| n.node_id.clone()).collect();
    assert_eq!(order[2], nodes[leader].name, "the leader goes last");
    let response = write_through_leader(
        &nodes,
        &all,
        RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        },
    )
    .await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let mut drained_by_rollout = BTreeSet::new();
    loop {
        let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
        let desired = nodes[leader].council.desired_state().await;
        let placements = desired
            .scheduling
            .get(&AppId::new("web", "default"))
            .cloned()
            .unwrap_or_default();
        assert!(placements.len() >= 2, "below the budget: {placements:?}");
        let Some(rollout) = &desired.os_rollout else {
            break;
        };
        // A finished rollout stays in the slot until the leader clears it.
        assert!(
            matches!(
                rollout.phase,
                OsRolloutPhase::Running | OsRolloutPhase::Completed
            ),
            "{rollout:?}"
        );
        let held: Vec<&str> = rollout
            .nodes
            .iter()
            .filter(|n| matches!(n.phase, OsNodePhase::Draining | OsNodePhase::Updating))
            .map(|n| n.node_id.as_str())
            .collect();
        assert!(held.len() <= 1, "one node at a time: {held:?}");
        for node in held {
            if let Some(record) = desired.drains.get(node) {
                assert_eq!(record.set_by, "OS rollout os-test");
                drained_by_rollout.insert(node.to_string());
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the rollout didn't finish: {rollout:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let leader = wait_for_leader(&nodes, &all, Duration::from_secs(30)).await;
    let desired = nodes[leader].council.desired_state().await;
    let ended = desired
        .os_rollout_history
        .last()
        .expect("the rollout ended");
    assert_eq!(ended.phase, OsRolloutPhase::Completed, "{ended:?}");
    assert_eq!(
        drained_by_rollout.len(),
        3,
        "every node was drained: {drained_by_rollout:?}"
    );
    let staged = staged.lock().unwrap().clone();
    let staged_order: Vec<&str> = staged.iter().map(|(node, _)| node.as_str()).collect();
    assert_eq!(staged_order, order, "one at a time, in the planned order");
    for (node, web) in &staged {
        assert!(
            !web.contains(node),
            "{node} was told to update while it held a web replica: {web:?}"
        );
    }
    assert!(desired.drains.is_empty(), "{:?}", desired.drains);
    assert!(desired.cordons.is_empty(), "every node uncordoned");
    // #661: the timeline says whose drains these were, and never sends the
    // operator to `relish uncordon`, which doesn't end a rollout's drain.
    wait_until(
        "the rollout's drains in the timeline",
        Duration::from_secs(60),
        async || {
            let entries = cluster_timeline(&nodes[leader], Some(bearer)).await;
            entries.iter().any(|entry| {
                entry.kind == "drain"
                    && entry.details.get("change").map(String::as_str) == Some("ended")
            })
        },
    )
    .await;
    let entries = cluster_timeline(&nodes[leader], Some(bearer)).await;
    for entry in entries.iter().filter(|entry| entry.kind == "drain") {
        let message = entry.message.lines().join(" ");
        assert_eq!(
            entry.details.get("owner").map(String::as_str),
            Some("os_rollout"),
            "{message}"
        );
        assert_eq!(
            entry.details.get("rollout_id").map(String::as_str),
            Some("os-test"),
            "{message}"
        );
        assert!(message.contains("OS rollout os-test"), "{message}");
        assert!(!message.contains("relish uncordon"), "{message}");
    }
    wait_until(
        "two web replicas running after the rollout",
        Duration::from_secs(90),
        async || running_replicas(&nodes, &all, "web").await.len() == 2,
    )
    .await;
    fixture.root.cancel();
}

/// #3212: an OS rollout reboots every node, the leader last, and each
/// reboot empties that node's events ring, so the rollout's own story used
/// to vanish from `relish timeline` exactly when an operator read it back.
/// Here the leader is killed (its reboot, as far as its memory goes) right
/// after it tells itself to update. A survivor takes over and finishes the
/// rollout, and the timeline, read from it, still has every node's every
/// step: the steps are in the rollout's record in Raft, not in a ring.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn an_os_rollouts_steps_outlive_the_leader_it_reboots() {
    use reliaburger::os::rollout::{OsNodePhase, OsRolloutPhase};
    assert!(cluster_tests_enabled());

    let operator = reliaburger::sesame::token::create_token(
        "alice",
        reliaburger::sesame::types::ApiRole::Admin,
        Default::default(),
        None,
    )
    .unwrap();
    let bearer = operator.plaintext.as_str();
    let mut fixture = Fixture::new();
    let with_tasks = || NodePlacement {
        task_arrays: true,
        ..NodePlacement::default()
    };
    let mut nodes = vec![
        fixture
            .start_node_with(
                390,
                vec![],
                true,
                Some(operator.token.clone()),
                with_tasks(),
            )
            .await,
    ];
    for index in 391..393 {
        let seed = fixture.gossip(390);
        nodes.push(
            fixture
                .start_node_with(
                    index,
                    vec![seed],
                    true,
                    Some(operator.token.clone()),
                    with_tasks(),
                )
                .await,
        );
    }
    let all = [0, 1, 2];
    let (leader, others) = settled_roles(&nodes).await;
    wait_until(
        "all nodes reporting to the leader",
        Duration::from_secs(60),
        async || {
            leader_state(&nodes, &all)
                .await
                .is_some_and(|state| state.reports.len() == 3)
        },
    )
    .await;

    let staged = Arc::new(std::sync::Mutex::new(Vec::new()));
    for node in &nodes {
        tokio::spawn(reliaburger::os::rollout::run_rollout(
            node.council.clone(),
            FakeOsFleet {
                council: node.council.clone(),
                staged: staged.clone(),
            },
            node.name.clone(),
            reliaburger::os::rollout::LeaderViews {
                membership_rx: node.membership_rx.clone(),
                aggregated_rx: node.aggregated_rx.clone(),
                task_arrays: node.task_arrays.clone(),
                known_members: node.known_members.clone(),
            },
            fixture.root.child_token(),
        ));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rollout = reliaburger::os::rollout::plan(
        "os-steps",
        OS_TARGET,
        "https://example/os-channel.json",
        &nodes[leader].name,
        nodes
            .iter()
            .map(|node| (node.name.clone(), node.name.clone(), true, OS_FROM.into()))
            .collect(),
        now,
    );
    let order: Vec<String> = rollout.nodes.iter().map(|n| n.node_id.clone()).collect();
    assert_eq!(order[2], nodes[leader].name, "the leader goes last");
    let response = write_through_leader(
        &nodes,
        &all,
        RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        },
    )
    .await;
    assert!(
        !matches!(response, CouncilResponse::Refused { .. }),
        "{response:?}"
    );

    // The leader tells itself to update: it "reboots", and takes its ring
    // with it.
    wait_until(
        "the leader told to update itself",
        Duration::from_secs(300),
        async || {
            let desired = nodes[leader].council.desired_state().await;
            desired.os_rollout.as_ref().is_some_and(|rollout| {
                rollout.nodes[2].phase == OsNodePhase::Updating
                    || rollout.phase != OsRolloutPhase::Running
            })
        },
    )
    .await;
    kill(&nodes[leader]).await;

    let survivor = wait_for_leader(&nodes, &others, Duration::from_secs(60)).await;
    wait_until(
        "the rollout finished by the new leader",
        Duration::from_secs(120),
        async || {
            let desired = nodes[survivor].council.desired_state().await;
            desired.os_rollout.is_none()
                && desired
                    .os_rollout_history
                    .last()
                    .is_some_and(|ended| ended.rollout_id == "os-steps")
        },
    )
    .await;
    let desired = nodes[survivor].council.desired_state().await;
    let ended = desired.os_rollout_history.last().unwrap();
    assert_eq!(ended.phase, OsRolloutPhase::Completed, "{ended:?}");

    let entries = cluster_timeline(&nodes[survivor], Some(bearer)).await;
    // The first node's drain started under the old leader, which recorded
    // it in its own ring: that's gone.
    assert_eq!(
        drain_changes(&entries, &order[0], "started"),
        0,
        "the old leader's ring should be gone with it"
    );
    let steps: Vec<(Option<&str>, &str)> = entries
        .iter()
        .rev()
        .filter(|entry| entry.kind == "os_rollout")
        .map(|entry| {
            assert_eq!(
                entry.details.get("rollout").map(String::as_str),
                Some("os-steps")
            );
            (entry.node.as_deref(), entry.details["change"].as_str())
        })
        .collect();
    let mut wanted = vec![(None, "started")];
    for node in &order {
        for change in ["draining", "updating", "back"] {
            wanted.push((Some(node.as_str()), change));
        }
    }
    wanted.push((None, "completed"));
    assert_eq!(steps, wanted, "every step of every node, in order");
    fixture.root.cancel();
}

/// The drain on `node` as `leader` answers it: from its desired state and
/// the drained node's fresh report, as the API's status route does. These
/// nodes have no task executor, so they run no job chunks; the task-array
/// cluster suite drains a node that does.
fn drain_status(
    leader: &WiredNode,
    desired: &reliaburger::council::types::DesiredState,
    node: &str,
    now_unix_secs: u64,
) -> Option<reliaburger::cluster::drain::DrainStatus> {
    let node_id = NodeId::new(node);
    let runs = reliaburger::cluster::drain::node_activity(
        &leader.aggregated_rx.borrow(),
        &node_id,
        Some(Default::default()),
        reliaburger::cluster::drain::NodePresence::Present,
    );
    reliaburger::cluster::drain::status(desired, node, now_unix_secs, runs)
}

/// The nodes whose reports, in the leader's view, show a serving `app`
/// replica, one entry per replica.
async fn serving_replicas(nodes: &[WiredNode], among: &[usize], app: &str) -> Vec<String> {
    let Some(state) = leader_state(nodes, among).await else {
        return Vec::new();
    };
    state
        .reports
        .iter()
        .flat_map(|(node, report)| {
            report
                .running_apps
                .iter()
                .filter(|instance| {
                    instance.app_name == app
                        && instance.health_status
                            == reliaburger::reporting::types::ReportHealthStatus::Healthy
                })
                .map(|_| node.0.clone())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// POST `manifest` to `node`'s apply route as `bearer`, answering the
/// status and body, or `None` when the node is gone.
async fn post_apply(node: &WiredNode, bearer: &str, manifest: &str) -> Option<(u16, String)> {
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/apply", node.api_port))
        .bearer_auth(bearer)
        .body(manifest.to_string())
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    Some((status, response.text().await.unwrap_or_default()))
}

/// #1117: a leader killed while it applies apps under a policy leaves the
/// policy in force. The new leader holds the same policy set at the same
/// generation, refuses an app that breaks it, and accepts the interrupted
/// apply when it's sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_leader_killed_during_an_apply_under_policy_leaves_the_policy_enforced() {
    assert!(cluster_tests_enabled());
    let operator = reliaburger::sesame::token::create_token(
        "operator",
        reliaburger::sesame::types::ApiRole::Admin,
        Default::default(),
        None,
    )
    .unwrap();
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(400, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 401..403 {
        let seed = fixture.gossip(400);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    let (leader, survivors) = settled_roles(&nodes).await;

    let policy = "[policy.no-latest]\ndeny = \"app.image.endsWith(':latest')\"\n";
    let (status, body) = post_apply(&nodes[leader], &operator.plaintext, policy)
        .await
        .expect("the leader answers");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("policy no-latest: committed"), "{body}");

    // Twenty pinned apps, applied while the leader is killed.
    let apps: String = (0..20)
        .map(|index| format!("[app.web-{index}]\nimage = 'web:v{index}'\n"))
        .collect();
    let interrupted = {
        let api_port = nodes[leader].api_port;
        let bearer = operator.plaintext.clone();
        let apps = apps.clone();
        tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("http://127.0.0.1:{api_port}/v1/apply"))
                .bearer_auth(bearer)
                .body(apps)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .ok()
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    kill(&nodes[leader]).await;
    let _ = interrupted.await;

    let successor = wait_for_leader(&nodes, &survivors, Duration::from_secs(90)).await;
    let state = nodes[successor].council.desired_state().await;
    assert!(state.policies.contains_key("no-latest"));
    assert_eq!(state.policy_generation, 1);

    // The new leader enforces the same set.
    let mut refused = None;
    wait_until(
        "the new leader judges an apply",
        Duration::from_secs(60),
        async || {
            let leader = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
            refused = post_apply(
                &nodes[leader],
                &operator.plaintext,
                "[app.bad]\nimage = 'bad:latest'\n",
            )
            .await;
            refused.as_ref().is_some_and(|(status, _)| *status != 503)
        },
    )
    .await;
    let (status, body) = refused.unwrap();
    assert_eq!(status, 422, "{body}");
    assert!(
        body.contains("policy no-latest denies app default/bad"),
        "{body}"
    );

    // Sending the interrupted apply again commits every app, fenced on the
    // generation the new leader holds.
    let leader = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
    let (status, body) = post_apply(&nodes[leader], &operator.plaintext, &apps)
        .await
        .expect("the new leader answers");
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("\"Error\""), "{body}");
    let state = nodes[leader].council.desired_state().await;
    for index in 0..20 {
        assert!(
            state
                .apps
                .contains_key(&AppId::new(format!("web-{index}"), "default"))
        );
    }
    assert!(!state.apps.contains_key(&AppId::new("bad", "default")));
    fixture.root.cancel();
}

// --- The 0.2.4 exit test (#1126) and break-glass on a cluster (#1311) -------

/// The four policies platform teams ask for most, exactly as published.
const PLATFORM_POLICIES: &str = include_str!("../examples/policies/platform.toml");

fn admin_token(name: &str) -> reliaburger::sesame::token::CreatedToken {
    reliaburger::sesame::token::create_token(
        name,
        reliaburger::sesame::types::ApiRole::Admin,
        Default::default(),
        None,
    )
    .unwrap()
}

/// Give every node's API `token`, as `relish token create` would.
async fn grant(nodes: &[WiredNode], token: &reliaburger::sesame::types::ApiToken) {
    for node in nodes {
        if let Some(store) = &node.token_store {
            store.write().await.push(token.clone());
        }
    }
}

/// POST `manifest` to `/v1/apply` on whichever node in `among` leads, until
/// one answers with something other than "no leader".
async fn apply_on_leader(
    nodes: &[WiredNode],
    among: &[usize],
    bearer: &str,
    manifest: &str,
) -> (u16, String) {
    let mut answer = None;
    wait_until(
        "a leader answers an apply",
        Duration::from_secs(90),
        async || {
            let leader = wait_for_leader(nodes, among, Duration::from_secs(60)).await;
            answer = post_apply(&nodes[leader], bearer, manifest).await;
            answer.as_ref().is_some_and(|(status, _)| *status != 503)
        },
    )
    .await;
    answer.unwrap()
}

/// POST `/v1/policies/{name}/delete` to `node` as `bearer`.
async fn delete_policy(node: &WiredNode, bearer: &str, name: &str) -> Option<(u16, String)> {
    let response = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/v1/policies/{name}/delete",
            node.api_port
        ))
        .bearer_auth(bearer)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    Some((status, response.text().await.unwrap_or_default()))
}

fn run_git(dir: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "exit-test")
        .env("GIT_AUTHOR_EMAIL", "exit-test@example.com")
        .env("GIT_COMMITTER_NAME", "exit-test")
        .env("GIT_COMMITTER_EMAIL", "exit-test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

fn commit(repository: &std::path::Path, file: &str, contents: &str, message: &str) {
    std::fs::write(repository.join(file), contents).unwrap();
    run_git(repository, &["add", "."]);
    run_git(repository, &["commit", "-q", "-m", message]);
}

/// Run the GitOps loop on every node, as `bun --cluster` does: only the
/// leader syncs, so a new leader carries on where a killed one stopped.
/// Each loop stops with its node. Hold the returned senders, the webhook
/// channels, until the test ends.
fn start_gitops(
    nodes: &[WiredNode],
    repository: &std::path::Path,
    data: &std::path::Path,
) -> Vec<tokio::sync::mpsc::Sender<()>> {
    nodes
        .iter()
        .map(|node| {
            let (webhook_tx, webhook_rx) = tokio::sync::mpsc::channel(4);
            reliaburger::lettuce::runner::spawn_gitops_sync(
                std::sync::Arc::clone(&node.council),
                Some(reliaburger::lettuce::types::GitOpsConfig {
                    repo: repository.to_string_lossy().to_string(),
                    branch: "main".to_string(),
                    path: "/".to_string(),
                    poll_interval_secs: 1,
                    require_signed_commits: false,
                    trusted_signing_keys: vec![],
                    webhook_secret: None,
                    webhook_rate_limit: 10,
                }),
                webhook_rx,
                data.join(&node.name),
                node.shutdown.clone(),
                None,
            );
            webhook_tx
        })
        .collect()
}

/// The `TEAM` a stored app runs with, if any.
fn team_of(state: &reliaburger::council::types::DesiredState, app: &AppId) -> Option<String> {
    let spec = serde_json::to_value(state.apps.get(app)?).ok()?;
    spec["env"]["TEAM"].as_str().map(str::to_string)
}

/// The leader's last GitOps error, read from whichever node in `among`
/// leads, and whether `app` is in its desired state.
async fn gitops_outcome(nodes: &[WiredNode], among: &[usize], app: &AppId) -> (bool, String) {
    let Some(leader) = leader_of(nodes, among).await else {
        return (false, String::new());
    };
    let state = nodes[leader].council.desired_state().await;
    let error = state
        .gitops_sync_state
        .as_ref()
        .and_then(|sync| sync.last_error.clone())
        .unwrap_or_default();
    (state.apps.contains_key(app), error)
}

/// #1126, the exit test's first two items: the four platform policies,
/// written in TOML and applied unchanged, enforced through both `relish
/// apply` and GitOps, and still enforced, at the same generation, by the
/// leader that takes over when the first is killed during an apply.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn the_platform_policies_hold_through_apply_gitops_and_a_leader_kill() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(500, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 501..503 {
        let seed = fixture.gossip(500);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    let (leader, followers) = settled_roles(&nodes).await;
    let admin = operator.plaintext.as_str();

    let (status, body) = post_apply(&nodes[leader], admin, "[namespace.prod]\n")
        .await
        .expect("the leader answers");
    assert_eq!(status, 200, "{body}");
    let (status, body) = post_apply(&nodes[leader], admin, PLATFORM_POLICIES)
        .await
        .expect("the leader answers");
    assert_eq!(status, 200, "{body}");
    for policy in [
        "no-latest",
        "prod-needs-memory-limits",
        "team-env",
        "trusted-registries",
    ] {
        assert!(
            body.contains(&format!("policy {policy}: committed")),
            "{body}"
        );
    }
    let generation = nodes[leader]
        .council
        .desired_state()
        .await
        .policy_generation;

    // Through `relish apply`, sent to a follower, which passes the apply
    // and the caller's token to the leader: each rule refuses its case.
    let refusals = [
        (
            "[app.web]\nnamespace = 'prod'\nimage = 'registry.example.com/web:1.4'\n",
            "policy prod-needs-memory-limits denies app prod/web",
        ),
        (
            "[app.web]\nimage = 'registry.example.com/web:latest'\n",
            "policy no-latest denies app default/web",
        ),
        (
            "[app.web]\nimage = 'docker.io/library/nginx:1.27'\n",
            "policy trusted-registries denies app default/web",
        ),
        (
            "[app.web]\nimage = 'registry.example.com/web:1.4'\nenv = { TEAM = '' }\n",
            "policy team-env denies app default/web",
        ),
    ];
    for (manifest, denial) in refusals {
        let (status, body) = post_apply(&nodes[followers[0]], admin, manifest)
            .await
            .expect("the follower answers");
        assert_eq!(status, 422, "{manifest}: {body}");
        assert!(body.contains(denial), "{denial}: {body}");
    }
    let (status, body) = post_apply(
        &nodes[followers[1]],
        admin,
        "[app.web]\nnamespace = 'prod'\nimage = 'registry.example.com/web:1.4'\nmemory = '256Mi-1Gi'\n",
    )
    .await
    .expect("the follower answers");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("policy team-env fills env.TEAM = \\\"platform\\\""),
        "{body}"
    );
    let state = nodes[leader].council.desired_state().await;
    let web = AppId::new("web", "prod");
    assert_eq!(team_of(&state, &web).as_deref(), Some("platform"));
    assert!(
        state.declared_apps.contains_key(&web),
        "the declared spec is kept beside the filled one"
    );

    // Through GitOps: a commit with three apps lands the one that passes
    // and names the policy that refused each of the others.
    let repository = tempfile::tempdir().unwrap();
    run_git(repository.path(), &["init", "-q", "-b", "main"]);
    commit(
        repository.path(),
        "apps.toml",
        "[app.api]\nnamespace = 'prod'\nimage = 'ghcr.io/example/api:2.0'\nmemory = '128Mi'\n\n\
         [app.mirror]\nimage = 'docker.io/library/nginx:1.27'\n\n\
         [app.untagged]\nimage = 'registry.example.com/untagged'\n",
        "three apps",
    );
    let gitops_data = tempfile::tempdir().unwrap();
    let _webhooks = start_gitops(&nodes, repository.path(), gitops_data.path());
    let api = AppId::new("api", "prod");
    let mut last_error = String::new();
    wait_until(
        "GitOps reports its partial result",
        Duration::from_secs(60),
        async || {
            let (landed, error) = gitops_outcome(&nodes, &[0, 1, 2], &api).await;
            last_error = error;
            landed && last_error.contains("untagged")
        },
    )
    .await;
    assert!(
        last_error.contains("app.default/mirror: denied by policy trusted-registries"),
        "{last_error}"
    );
    assert!(
        last_error.contains("app.default/untagged: denied by policy no-latest"),
        "{last_error}"
    );
    let leader = wait_for_leader(&nodes, &[0, 1, 2], Duration::from_secs(30)).await;
    let state = nodes[leader].council.desired_state().await;
    assert_eq!(team_of(&state, &api).as_deref(), Some("platform"));
    assert!(!state.apps.contains_key(&AppId::new("mirror", "default")));
    let survivors: Vec<usize> = (0..3).filter(|&index| index != leader).collect();

    // Kill the leader while it applies twenty apps under the policies.
    let apps: String = (0..20)
        .map(|index| {
            format!("[app.batch-{index}]\nimage = 'registry.example.com/batch:v{index}'\n")
        })
        .collect();
    let interrupted = {
        let api_port = nodes[leader].api_port;
        let bearer = operator.plaintext.clone();
        let apps = apps.clone();
        tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("http://127.0.0.1:{api_port}/v1/apply"))
                .bearer_auth(bearer)
                .body(apps)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .ok()
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    kill(&nodes[leader]).await;
    let _ = interrupted.await;

    // The new leader holds the same four policies at the same generation.
    let successor = wait_for_leader(&nodes, &survivors, Duration::from_secs(90)).await;
    let state = nodes[successor].council.desired_state().await;
    assert_eq!(state.policies.len(), 4, "{:?}", state.policies.keys());
    assert_eq!(state.policy_generation, generation);

    // It refuses through `relish apply`...
    let (status, body) = apply_on_leader(
        &nodes,
        &survivors,
        admin,
        "[app.bad]\nimage = 'registry.example.com/bad:latest'\n",
    )
    .await;
    assert_eq!(status, 422, "{body}");
    assert!(
        body.contains("policy no-latest denies app default/bad"),
        "{body}"
    );

    // ...and through GitOps, whose loop on the new leader picks up the
    // next commit.
    commit(
        repository.path(),
        "more.toml",
        "[app.worker]\nimage = 'registry.example.com/worker:3'\n\n\
         [app.drifter]\nimage = 'registry.example.com/drifter:latest'\n",
        "two more apps",
    );
    let worker = AppId::new("worker", "default");
    wait_until(
        "the new leader's GitOps sync",
        Duration::from_secs(60),
        async || {
            let (landed, error) = gitops_outcome(&nodes, &survivors, &worker).await;
            last_error = error;
            landed && last_error.contains("drifter")
        },
    )
    .await;
    assert!(
        last_error.contains("app.default/drifter: denied by policy no-latest"),
        "{last_error}"
    );

    // Sending the interrupted apply again commits every app, each with
    // its team filled in.
    let (status, body) = apply_on_leader(&nodes, &survivors, admin, &apps).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("\"Error\""), "{body}");
    let leader = wait_for_leader(&nodes, &survivors, Duration::from_secs(30)).await;
    let state = nodes[leader].council.desired_state().await;
    for index in 0..20 {
        let app = AppId::new(format!("batch-{index}"), "default");
        assert_eq!(
            team_of(&state, &app).as_deref(),
            Some("platform"),
            "{app:?}"
        );
    }
    assert!(!state.apps.contains_key(&AppId::new("bad", "default")));
    assert!(!state.apps.contains_key(&AppId::new("drifter", "default")));
    fixture.root.cancel();
}

/// #1311 item 3 and the exit test's break-glass: a policy that denies
/// everything refuses every app and job, for admins too, but never a
/// policy write. With its leader killed, an admin removes it through a
/// follower of the new leader, and applies work again. A deployer can't
/// remove it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn an_admin_removes_a_policy_that_denies_everything_through_any_node() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(600, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 601..603 {
        let seed = fixture.gossip(600);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    let deployer = reliaburger::sesame::token::create_token(
        "ci",
        reliaburger::sesame::types::ApiRole::Deployer,
        Default::default(),
        None,
    )
    .unwrap();
    grant(&nodes, &deployer.token).await;
    let (leader, followers) = settled_roles(&nodes).await;
    let admin = operator.plaintext.as_str();

    let broken = "[policy.broken]\napplies_to = 'both'\ndeny = 'true'\nmessage = 'a typo that denies everything'\n";
    let (status, body) = post_apply(&nodes[followers[0]], admin, broken)
        .await
        .expect("the follower answers");
    assert_eq!(status, 200, "{body}");

    let app = "[app.web]\nimage = 'registry.example.com/web:1'\n";
    let job = "[job.report]\nimage = 'registry.example.com/report:1'\ncommand = ['report']\n";
    for (bearer, manifest, denial) in [
        (
            deployer.plaintext.as_str(),
            app,
            "policy broken denies app default/web",
        ),
        (admin, app, "policy broken denies app default/web"),
        (admin, job, "policy broken denies job default/report"),
    ] {
        let (status, body) = post_apply(&nodes[followers[1]], bearer, manifest)
            .await
            .expect("the follower answers");
        assert_eq!(status, 422, "{manifest}: {body}");
        assert!(body.contains(denial), "{denial}: {body}");
    }
    // A policy never judges a policy, so policy writes still work.
    let (status, body) = post_apply(
        &nodes[followers[1]],
        admin,
        "[policy.harmless]\naction = 'warn'\ndeny = 'false'\n",
    )
    .await
    .expect("the follower answers");
    assert_eq!(status, 200, "{body}");

    kill(&nodes[leader]).await;
    let successor = wait_for_leader(&nodes, &followers, Duration::from_secs(90)).await;
    let follower = followers
        .into_iter()
        .find(|&index| index != successor)
        .expect("two survivors");

    // Only an admin may remove it.
    let (status, body) = delete_policy(&nodes[follower], &deployer.plaintext, "broken")
        .await
        .expect("the follower answers");
    assert_eq!(status, 403, "{body}");
    let mut answer = None;
    wait_until(
        "the policy delete reaches the new leader",
        Duration::from_secs(60),
        async || {
            answer = delete_policy(&nodes[follower], admin, "broken").await;
            answer.as_ref().is_some_and(|(status, _)| *status != 503)
        },
    )
    .await;
    let (status, body) = answer.unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"deleted\""), "{body}");

    let (status, body) =
        apply_on_leader(&nodes, &[successor, follower], &deployer.plaintext, app).await;
    assert_eq!(status, 200, "{body}");
    for index in [successor, follower] {
        let node = &nodes[index];
        wait_until(
            "both survivors apply the delete",
            Duration::from_secs(30),
            async || {
                let state = node.council.desired_state().await;
                !state.policies.contains_key("broken")
                    && state.policies.contains_key("harmless")
                    && state.apps.contains_key(&AppId::new("web", "default"))
            },
        )
        .await;
    }
    fixture.root.cancel();
}

// The example controller, compiled in as the portable suite does: it
// imports nothing from `reliaburger`, only HTTP and JSON.
#[allow(dead_code)]
#[path = "../examples/controller/main.rs"]
mod controller;

const POSTGRES_PAIR: &str = include_str!("../examples/controller/postgres-pair.toml");

/// The published Postgres pair template with a stand-in for Postgres. The
/// fixture's nodes run each container's command as a host process and pull
/// nothing, so the image can't run, and a host process can't enforce a
/// memory limit, so the template's limit has to go too. The stand-in keeps
/// the rest of the shape, one instance per member, a port, pinned to its
/// rack, owned by the controller, and listens on its port with
/// [`stand_in_command`]: the app has a `port` and no `[health]`, so it's
/// ready only once that port accepts a connection (#634). Its image comes
/// from a registry the platform policies trust, so the controller's writes
/// pass them.
///
/// The stand-in listens on `port`, in place of the template's 5432, which a
/// developer's own Postgres may hold: a leased port, which no other test, in
/// this run or another on the host, binds (#3078).
fn stand_in_pair(port: u16) -> String {
    let image = "image = \"postgres:${version}\"\n";
    let memory = "memory = \"256Mi-1Gi\"\n";
    let port_line = "port = 5432\n";
    for (line, what) in [(image, "image"), (memory, "memory"), (port_line, "port")] {
        assert!(
            POSTGRES_PAIR.contains(line),
            "the template's {what} line moved"
        );
    }
    POSTGRES_PAIR
        .replace(memory, "")
        .replace(port_line, &format!("port = {port}\n"))
        .replace(
            image,
            &format!(
                "image = \"registry.example.com/postgres:${{version}}\"\n\
                 command = {}\n",
                toml::Value::from(stand_in_command(port))
            ),
        )
}

/// The stand-in for Postgres: a Python HTTP server on `port`.
///
/// Not `python3 -m http.server`: its `HTTPServer` looks up the name of the
/// address it bound (`socket.getfqdn`) before it listens. Where that reverse
/// lookup is slow the port refuses connections for as long, and the app is
/// never ready within the controller's threshold. On the Studio after its
/// macOS upgrade, Homebrew's Python 3.13 took 35 seconds to look up
/// `127.0.0.1`, so the controller failed a healthy `db-a` over every run
/// (#3042). `socketserver.TCPServer` binds and listens without a lookup.
fn stand_in_command(port: u16) -> Vec<String> {
    let server = format!(
        "import http.server as h, socketserver as s; \
         s.TCPServer.allow_reuse_address = True; \
         s.TCPServer(('127.0.0.1', {port}), h.SimpleHTTPRequestHandler).serve_forever()"
    );
    vec!["python3".to_string(), "-c".to_string(), server]
}

/// Check that the stand-in accepts connections within a few seconds of
/// starting, well inside the controller's `CHECK_THRESHOLD` checks, whatever
/// the host's reverse DNS does (#3042). Python's `http.server` module didn't
/// on the Studio: it listened only after a 35-second lookup of `127.0.0.1`,
/// and the failover test then failed at its steady checks, far from the
/// cause. It runs on a port of its own, before the cluster starts.
async fn assert_stand_in_listens_promptly() {
    // Leased: a port from a dropped `bind(0)` can be another process's by
    // the time the stand-in binds it (#3030).
    let port = bun_process::reserve_port_block(1);
    let command = stand_in_command(port);
    let mut child = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(5);
    let listening = loop {
        let attempt = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::TcpStream::connect(local(port)),
        )
        .await;
        if matches!(attempt, Ok(Ok(_))) {
            break true;
        }
        if tokio::time::Instant::now() > deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let _ = child.kill().await;
    assert!(
        listening,
        "the stand-in didn't listen on {port} within {:?}; \
         does the host's reverse DNS lookup of 127.0.0.1 hang?",
        started.elapsed()
    );
}

/// The node, by name, whose report lists `app` running, as the leader in
/// `among` sees it.
async fn running_on(nodes: &[WiredNode], among: &[usize], app: &str) -> Option<String> {
    node_running_app(&leader_state(nodes, among).await?, app)
}

/// How often the test's controller checks. The example checks every five
/// seconds; with `CHECK_THRESHOLD` misses in a row before a failover, a
/// fresh app gets about fifteen seconds to be placed and started, which a
/// new leader's learning period needs.
const CHECK_INTERVAL: Duration = Duration::from_secs(2);
const CHECK_THRESHOLD: u32 = 7;
/// The threshold while the test waits for an app it has just written to
/// start. Fifteen seconds is time, and a busy host can spend it all placing
/// and starting a fresh app; the controller would then fail over from an app
/// that was only slow (#2955). Misses count only while the app has no
/// running instance, so this changes nothing once it runs.
const PATIENT_THRESHOLD: u32 = 1_000;

/// Wait one interval, then check once with the controller, logging what it
/// decided.
async fn check_once(
    controller: &mut controller::Controller,
    api: &controller::Api,
) -> Option<controller::Decision> {
    tokio::time::sleep(CHECK_INTERVAL).await;
    match controller.reconcile(api).await {
        Ok(decision) => {
            eprintln!("controller: {decision:?}");
            Some(decision)
        }
        Err(error) => {
            eprintln!("controller: {error}");
            None
        }
    }
}

/// #1126, the exit test's third item: a template plus a small external
/// controller that fails over a replica, against the public API only.
///
/// The controller is `examples/controller/main.rs`, driving the template in
/// `examples/controller/postgres-pair.toml`, with a stand-in for Postgres
/// (see [`stand_in_pair`]). Its token is scoped to `pg`, and the platform
/// policies are in force. It starts `db-a` on rack `a`; when the node on
/// rack `a` is killed, `db-a` has nowhere to run, and after
/// `CHECK_THRESHOLD` missed checks the controller applies `db-b`, which
/// runs on rack `b`, and deletes `db-a`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_controller_fails_a_templated_database_pair_over_when_its_node_dies() {
    assert!(cluster_tests_enabled());
    // The pair's port, leased before the cluster starts (#3141): a lease's
    // free-port check binds the port, and on macOS a workload the nodes
    // spawn meanwhile can inherit that socket and keep the port for its
    // life (#2597).
    let pair_port = bun_process::reserve_port_block(1);
    assert_stand_in_listens_promptly().await;
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_racked_node(700, vec![], operator.token.clone(), "a")
            .await,
    ];
    for (index, rack) in [(701, "b"), (702, "c")] {
        let seed = fixture.gossip(700);
        nodes.push(
            fixture
                .start_racked_node(index, vec![seed], operator.token.clone(), rack)
                .await,
        );
    }
    let scoped = reliaburger::sesame::token::create_token(
        "db-failover",
        reliaburger::sesame::types::ApiRole::Deployer,
        reliaburger::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["pg".to_string()]),
        },
        None,
    )
    .unwrap();
    grant(&nodes, &scoped.token).await;
    settled_roles(&nodes).await;
    let (status, body) = apply_on_leader(
        &nodes,
        &[0, 1, 2],
        &operator.plaintext,
        &format!("[namespace.pg]\n{PLATFORM_POLICIES}"),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    // The controller talks to the node on rack b, which survives. One
    // controller, so one count of misses, checks through either API: the
    // patient one while an app it wrote starts, the real threshold while
    // the test expects a failover or none.
    let settings = controller::Settings {
        endpoint: format!("http://127.0.0.1:{}", nodes[1].api_port),
        token: scoped.plaintext.clone(),
        ca_cert: None,
        name: "db-failover".to_string(),
        namespace: "pg".to_string(),
        manifest: stand_in_pair(pair_port),
        threshold: CHECK_THRESHOLD,
    };
    let api = controller::Api::new(settings.clone()).unwrap();
    let patient = controller::Api::new(controller::Settings {
        threshold: PATIENT_THRESHOLD,
        ..settings
    })
    .unwrap();
    let mut db_failover = controller::Controller::default();

    wait_until(
        "the controller starts db-a, running on rack a",
        Duration::from_secs(120),
        async || {
            let decision = check_once(&mut db_failover, &patient).await;
            matches!(decision, Some(controller::Decision::Wait { .. }))
                && running_on(&nodes, &[0, 1, 2], "db-a").await.as_deref()
                    == Some(nodes[0].name.as_str())
        },
    )
    .await;
    let db_a = AppId::new("db-a", "pg");
    let db_b = AppId::new("db-b", "pg");

    // Healthy, it's left alone: more checks than the threshold, and every
    // one waits. A controller that read the runtime's `running` from
    // `state`, which now says `ready` (#634), counted a healthy db-a as
    // down and failed it over every CHECK_THRESHOLD checks.
    for check in 0..=CHECK_THRESHOLD {
        let decision = check_once(&mut db_failover, &api).await;
        assert!(
            matches!(decision, Some(controller::Decision::Wait { .. })),
            "steady check {check}: {decision:?}"
        );
    }
    let state = nodes[1].council.desired_state().await;
    assert!(
        state.apps.contains_key(&db_a) && !state.apps.contains_key(&db_b),
        "the controller failed a healthy db-a over"
    );

    kill(&nodes[0]).await;
    wait_until(
        "the controller fails over to db-b",
        Duration::from_secs(150),
        async || {
            check_once(&mut db_failover, &api).await;
            let state = nodes[1].council.desired_state().await;
            !state.apps.contains_key(&db_a) && state.apps.contains_key(&db_b)
        },
    )
    .await;
    wait_until(
        "db-b runs on rack b",
        Duration::from_secs(120),
        async || {
            check_once(&mut db_failover, &patient).await;
            running_on(&nodes, &[1, 2], "db-b").await.as_deref() == Some(nodes[1].name.as_str())
        },
    )
    .await;

    let state = nodes[1].council.desired_state().await;
    let spec = &state.apps[&db_b];
    assert_eq!(spec.owner.as_deref(), Some("db-failover"));
    assert_eq!(
        spec.provenance.as_ref().map(|p| p.template.as_str()),
        Some("postgres-member")
    );
    assert_eq!(
        team_of(&state, &db_b).as_deref(),
        Some("platform"),
        "the controller's write is judged by the cluster's policies"
    );
    // Steady again: the standby runs, so the next check changes nothing.
    assert!(matches!(
        check_once(&mut db_failover, &api).await,
        Some(controller::Decision::Wait { .. })
    ));
    fixture.root.cancel();
}

/// How a lease-history test disrupts the leader part-way through.
#[derive(Clone, Copy)]
enum LeaderDisruption {
    /// Kill it, Raft core and all.
    Kill,
    /// Cut it off from the cluster (every cluster transport quiesced, as a
    /// `node-kill` fault does) while its API keeps answering, then heal it
    /// fifteen seconds later (#1415).
    Partition,
}

/// #1399: four clients take, renew, read and release test leases through
/// all three nodes while the leader is killed part-way, recording every
/// operation; the history must check as linearizable. The same test with
/// a deliberately broken read (a follower answering from its own copy
/// without confirming leadership) fails the check: see "Checking the
/// history, not just the invariants" in docs/testing.md.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1, a multi-core host and python3; run with make test-cluster"]
async fn a_lease_history_through_a_leader_kill_is_linearizable() {
    lease_history_is_linearizable_through(LeaderDisruption::Kill).await;
}

/// #1415: the same history while the leader is cut off rather than killed.
/// The old leader keeps answering API calls, and until it notices it has
/// lost the cluster it still believes it leads. So this is the test for a
/// stale read after a leader change: a read through the old leader that
/// answered from its own copy, past the new leader's first write, would
/// fail the check.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1, a multi-core host and python3; run with make test-cluster"]
async fn a_lease_history_through_a_leader_partition_is_linearizable() {
    lease_history_is_linearizable_through(LeaderDisruption::Partition).await;
}

async fn lease_history_is_linearizable_through(disruption: LeaderDisruption) {
    assert!(cluster_tests_enabled());
    let operator = admin_token("history");
    let mut fixture = Fixture::new();
    let leases = || NodePlacement {
        test_operations: true,
        ..NodePlacement::default()
    };
    let mut nodes = vec![
        fixture
            .start_node_with(500, vec![], false, Some(operator.token.clone()), leases())
            .await,
    ];
    for index in 501..503 {
        let seed = fixture.gossip(500);
        nodes.push(
            fixture
                .start_node_with(
                    index,
                    vec![seed],
                    false,
                    Some(operator.token.clone()),
                    leases(),
                )
                .await,
        );
    }
    let (leader, _) = settled_roles(&nodes).await;

    let token_file = fixture.data.path().join("history-token");
    std::fs::write(&token_file, &operator.plaintext).unwrap();
    let history = fixture.data.path().join("council-history.jsonl");
    let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release");
    let mut client = tokio::process::Command::new("python3");
    client
        .arg(scripts.join("council_history.py"))
        .args(["run", "--clients", "4", "--pause", "0.05", "--timeout", "5"])
        .args(["--duration", "40", "--history"])
        .arg(&history)
        .arg("--token-file")
        .arg(&token_file)
        .kill_on_drop(true);
    for node in &nodes {
        client
            .arg("--node")
            .arg(format!("{}={}", node.name, node.api_port));
    }
    let mut client = client.spawn().expect("python3 runs the history client");

    tokio::time::sleep(Duration::from_secs(15)).await;
    match disruption {
        LeaderDisruption::Kill => kill(&nodes[leader]).await,
        LeaderDisruption::Partition => {
            let gate = nodes[leader].partition_blocklists.node_gate.clone();
            gate.quiesce();
            // The test is only about a leader change if there is one: the
            // other two elect a leader while the old one is cut off.
            let others: Vec<usize> = (0..3).filter(|&index| index != leader).collect();
            let elected = wait_for_leader(&nodes, &others, Duration::from_secs(15)).await;
            assert_ne!(
                elected, leader,
                "no new leader while the old one was cut off"
            );
            // Leave the old leader cut off a while longer, so reads through
            // it meet the new leader's writes.
            tokio::time::sleep(Duration::from_secs(10)).await;
            gate.restore();
        }
    }
    let finished = tokio::time::timeout(Duration::from_secs(120), client.wait())
        .await
        .expect("the history client stops after its duration")
        .unwrap();
    assert!(finished.success(), "history client exited with {finished}");

    let checked = tokio::process::Command::new("python3")
        .arg(scripts.join("linearizability.py"))
        .arg("check")
        .arg(&history)
        .output()
        .await
        .unwrap();
    let result: serde_json::Value = serde_json::from_slice(&checked.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&checked.stderr)));
    assert_eq!(result["verdict"], "linearizable", "{result:#}");
    assert!(
        result["checked"].as_u64().unwrap_or(0) > 200,
        "too few operations checked: {result:#}"
    );
}

// --- Agent leases across a leader change (#1686) ---------------------------

/// POST `body` to `path` on `node` as `bearer`; `None` when the node is gone.
async fn post_json(
    node: &WiredNode,
    bearer: &str,
    path: &str,
    body: &str,
) -> Option<(u16, serde_json::Value)> {
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}{path}", node.api_port))
        .bearer_auth(bearer)
        .header("content-type", "application/json")
        .body(body.to_string())
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(serde_json::Value::Null);
    Some((status, body))
}

/// #1686: a lease taken through a follower lives in the council. It
/// survives the leader's death, still keeps a second holder out on the new
/// leader, and the new leader's reaper expires it on time, with a
/// `lease.expired` record in the audit log.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn an_agent_lease_survives_a_leader_change_and_the_new_leader_expires_it() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(700, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 701..703 {
        let seed = fixture.gossip(700);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    let (leader, followers) = settled_roles(&nodes).await;
    let capacity = admin_token("capacity");
    grant(&nodes, &capacity.token).await;
    let web = r#"{"kind":"app","namespace":"shop","app":"web"}"#;

    // Taken through a follower, which passes it to the leader.
    let (status, body) = post_json(
        &nodes[followers[0]],
        &operator.plaintext,
        "/v1/leases",
        &format!(r#"{{"target":{web},"purpose":"failover drill","ttl_seconds":30}}"#),
    )
    .await
    .expect("the follower answers");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["outcome"], "taken");
    let lease = nodes[leader]
        .council
        .desired_state()
        .await
        .agent_leases
        .leases["app:shop/web"]
        .clone();
    assert_eq!(lease.holder.name, "operator");

    kill(&nodes[leader]).await;
    let successor = wait_for_leader(&nodes, &followers, Duration::from_secs(90)).await;
    let state = nodes[successor].council.desired_state().await;
    assert_eq!(state.agent_leases.leases["app:shop/web"], lease);

    // The new leader still keeps a second holder out, naming the first.
    let mut held = None;
    wait_until(
        "the new leader answers a lease request",
        Duration::from_secs(60),
        async || {
            let leader = wait_for_leader(&nodes, &followers, Duration::from_secs(30)).await;
            held = post_json(
                &nodes[leader],
                &capacity.plaintext,
                "/v1/leases",
                &format!(r#"{{"target":{web},"purpose":"scaling"}}"#),
            )
            .await;
            held.as_ref().is_some_and(|(status, _)| *status != 503)
        },
    )
    .await;
    let (status, body) = held.unwrap();
    if reliaburger::testkit::lease::now_unix_millis() < lease.expires_at_unix_ms {
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "lease_held");
        assert_eq!(body["lease"]["holder"], "operator");
    }

    // The new leader's reaper removes it once its time has passed.
    wait_until(
        "the new leader's reaper expires the lease",
        Duration::from_secs(90),
        async || {
            let leader = wait_for_leader(&nodes, &followers, Duration::from_secs(30)).await;
            let leases = nodes[leader].council.desired_state().await.agent_leases;
            !leases
                .leases
                .values()
                .any(|held| held.holder.name == "operator")
        },
    )
    .await;
    assert!(reliaburger::testkit::lease::now_unix_millis() >= lease.expires_at_unix_ms);
    let leader = wait_for_leader(&nodes, &followers, Duration::from_secs(30)).await;
    let mut audit = serde_json::Value::Null;
    wait_until(
        "the expiry is in the audit log",
        Duration::from_secs(30),
        async || {
            let response = reqwest::Client::new()
                .get(format!(
                    "http://127.0.0.1:{}/v1/audit?action=lease.expired",
                    nodes[leader].api_port
                ))
                .bearer_auth(&operator.plaintext)
                .timeout(Duration::from_secs(30))
                .send()
                .await;
            if let Ok(response) = response {
                audit = response.json().await.unwrap_or_default();
            }
            audit["records"].as_array().is_some_and(|records| {
                records
                    .iter()
                    .any(|record| record["details"]["holder"] == "operator")
            })
        },
    )
    .await;
    let record = &audit["records"][0];
    assert_eq!(record["principal"], "system");
    assert_eq!(record["details"]["target"], "app:shop/web");
    fixture.root.cancel();
}

// --- Agent proposals across a leader change (#1682) -------------------------

/// #1682: an agent's proposal, made through a follower and approved by a
/// person through the other follower, applies in the same Raft entry as
/// its approval. It survives the leader's death as `applied`, and the
/// undo command, run against the new leader, puts the `before` revision
/// back exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_proposal_applied_before_a_leader_change_is_undone_on_the_new_leader() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(710, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 711..713 {
        let seed = fixture.gossip(710);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    let (leader, followers) = settled_roles(&nodes).await;
    let mut holmes = reliaburger::sesame::token::create_token(
        "holmes",
        reliaburger::sesame::types::ApiRole::Deployer,
        reliaburger::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["shop".to_string()]),
        },
        None,
    )
    .unwrap();
    holmes.token.kind = reliaburger::sesame::types::TokenKind::Agent;
    grant(&nodes, &holmes.token).await;

    let web = reliaburger::meat::AppId::new("web", "shop");
    let spec: reliaburger::config::app::AppSpec =
        toml::from_str("image = \"web:v1\"\nreplicas = 1\nnamespace = \"shop\"").unwrap();
    nodes[leader]
        .council
        .write(reliaburger::council::types::RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(spec),
        })
        .await
        .unwrap();
    let before = reliaburger::proposal::revision::current_revision(
        &nodes[leader].council.desired_state().await,
        &web,
    );

    // The agent proposes through one follower; it changes nothing yet.
    let (status, body) = post_json(
        &nodes[followers[0]],
        &holmes.plaintext,
        "/v1/proposals",
        r#"{"kind":"scale","namespace":"shop","app":"web","replicas":2,"reason":"failover drill"}"#,
    )
    .await
    .expect("the follower answers");
    assert_eq!(status, 201, "{body}");
    let id = body["id"].as_u64().unwrap();
    assert_eq!(body["undo"]["command"], format!("relish undo {id}"));
    // An agent token can't approve, even through the leader.
    let (status, _) = post_json(
        &nodes[leader],
        &holmes.plaintext,
        &format!("/v1/proposals/{id}/approve"),
        "",
    )
    .await
    .unwrap();
    assert_eq!(status, 403);

    // A person approves through the other follower: one entry applies it.
    let (status, body) = post_json(
        &nodes[followers[1]],
        &operator.plaintext,
        &format!("/v1/proposals/{id}/approve"),
        "",
    )
    .await
    .expect("the follower answers");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "applied");
    let applied = nodes[leader].council.desired_state().await;
    assert_eq!(
        applied.apps[&web].replicas,
        reliaburger::config::Replicas::Fixed(2)
    );

    kill(&nodes[leader]).await;
    let successor = wait_for_leader(&nodes, &followers, Duration::from_secs(90)).await;
    let state = nodes[successor].council.desired_state().await;
    let proposal = state
        .proposals
        .get(reliaburger::proposal::ProposalId(id))
        .unwrap();
    assert_eq!(proposal.state.name(), "applied");
    assert_eq!(
        state.apps[&web].replicas,
        reliaburger::config::Replicas::Fixed(2)
    );

    // The undo command, against whichever node leads now.
    let mut undone = None;
    wait_until(
        "the new leader undoes the proposal",
        Duration::from_secs(60),
        async || {
            let leader = wait_for_leader(&nodes, &followers, Duration::from_secs(30)).await;
            undone = post_json(
                &nodes[leader],
                &operator.plaintext,
                &format!("/v1/proposals/{id}/undo"),
                "",
            )
            .await;
            undone.as_ref().is_some_and(|(status, _)| *status != 503)
        },
    )
    .await;
    let (status, body) = undone.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "undone");
    let leader = wait_for_leader(&nodes, &followers, Duration::from_secs(30)).await;
    let state = nodes[leader].council.desired_state().await;
    assert_eq!(
        reliaburger::proposal::revision::current_revision(&state, &web),
        before
    );
    fixture.root.cancel();
}

/// The audit records with `action` on `node`, as `bearer` reads them.
async fn audit_records(node: &WiredNode, bearer: &str, action: &str) -> Vec<serde_json::Value> {
    let response = reqwest::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/v1/audit?action={action}",
            node.api_port
        ))
        .bearer_auth(bearer)
        .timeout(Duration::from_secs(30))
        .send()
        .await;
    let Ok(response) = response else {
        return Vec::new();
    };
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    body["records"].as_array().cloned().unwrap_or_default()
}

/// #1928: a follower that hasn't applied the entry creating a proposal
/// still passes a decision on it to the leader, which has it. The follower
/// here has stopped applying altogether (its Raft core is shut down, its API
/// still answers), so it can never have the proposal: before the fix it
/// answered 404 to approve, reject, withdraw and undo. The leader decides
/// as the caller, so each audit record names the person or agent who asked,
/// and makes every check: a person approving their own proposal, or one
/// scoped to another namespace, is refused by the leader, not let through
/// by the follower that can't see the proposal.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_follower_that_has_not_applied_a_proposal_passes_each_decision_to_the_leader() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(740, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 741..743 {
        let seed = fixture.gossip(740);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    let (leader, followers) = settled_roles(&nodes).await;
    let scope = reliaburger::sesame::types::TokenScope {
        apps: None,
        namespaces: Some(vec!["shop".to_string()]),
    };
    let mut holmes = reliaburger::sesame::token::create_token(
        "holmes",
        reliaburger::sesame::types::ApiRole::Deployer,
        scope.clone(),
        None,
    )
    .unwrap();
    holmes.token.kind = reliaburger::sesame::types::TokenKind::Agent;
    grant(&nodes, &holmes.token).await;
    let watson = reliaburger::sesame::token::create_token(
        "watson",
        reliaburger::sesame::types::ApiRole::Deployer,
        scope,
        None,
    )
    .unwrap();
    grant(&nodes, &watson.token).await;
    let lestrade = reliaburger::sesame::token::create_token(
        "lestrade",
        reliaburger::sesame::types::ApiRole::Deployer,
        reliaburger::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["yard".to_string()]),
        },
        None,
    )
    .unwrap();
    grant(&nodes, &lestrade.token).await;

    for app in ["web", "api", "db", "cache", "queue"] {
        let spec: reliaburger::config::app::AppSpec = toml::from_str(&format!(
            "image = \"{app}:v1\"\nreplicas = 1\nnamespace = \"shop\""
        ))
        .unwrap();
        nodes[leader]
            .council
            .write(RaftRequest::AppSpec {
                app_id: AppId::new(app, "shop"),
                spec: Box::new(spec),
            })
            .await
            .unwrap();
    }

    // The lagging follower stops applying; the other two still commit.
    let (creator, lagging) = (&nodes[followers[0]], &nodes[followers[1]]);
    lagging.council.shutdown().await.unwrap();

    let mut ids = BTreeMap::new();
    for app in ["web", "api", "db", "cache"] {
        let (status, body) = post_json(
            creator,
            &holmes.plaintext,
            "/v1/proposals",
            &format!(
                r#"{{"kind":"scale","namespace":"shop","app":"{app}","replicas":2,"reason":"drill"}}"#
            ),
        )
        .await
        .expect("the follower answers");
        assert_eq!(status, 201, "{body}");
        ids.insert(app, body["id"].as_u64().unwrap());
    }
    let id = reliaburger::proposal::ProposalId;
    let local = lagging.council.desired_state().await;
    assert!(
        ids.values()
            .all(|&each| local.proposals.get(id(each)).is_none()),
        "the lagging follower has none of the proposals"
    );

    let decisions = [
        ("approve", ids["web"], &watson, "applied"),
        ("reject", ids["api"], &watson, "rejected"),
        ("withdraw", ids["db"], &holmes, "withdrawn"),
        ("undo", ids["web"], &watson, "undone"),
        ("approve", ids["cache"], &watson, "applied"),
    ];
    for (decision, proposal, by, state) in decisions {
        let body = if decision == "reject" {
            r#"{"reason":"not now"}"#
        } else {
            ""
        };
        let (status, answer) = post_json(
            lagging,
            &by.plaintext,
            &format!("/v1/proposals/{proposal}/{decision}"),
            body,
        )
        .await
        .expect("the lagging follower answers");
        assert_eq!(status, 200, "{decision} {proposal}: {answer}");
        assert_eq!(answer["state"], state, "{decision} {proposal}: {answer}");
    }

    // The leader's checks still hold for a decision the lagging follower
    // passes on. A person can't approve their own proposal: only the
    // leader, which holds it, knows who wrote it, so a 403 naming the
    // author (and not the follower's 404) shows the leader judged it.
    let (status, body) = post_json(
        creator,
        &watson.plaintext,
        "/v1/proposals",
        r#"{"kind":"scale","namespace":"shop","app":"queue","replicas":2,"reason":"drill"}"#,
    )
    .await
    .expect("the follower answers");
    assert_eq!(status, 201, "{body}");
    ids.insert("queue", body["id"].as_u64().unwrap());
    let queue = ids["queue"];
    let (status, body) = post_json(
        lagging,
        &watson.plaintext,
        &format!("/v1/proposals/{queue}/approve"),
        "",
    )
    .await
    .expect("the lagging follower answers");
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "forbidden", "{body}");
    assert_eq!(
        body["error"],
        format!("watson made proposal {queue} and can't approve it; another person must"),
        "{body}"
    );
    // A deployer scoped to another namespace gets the leader's answer for
    // a proposal outside its scope, the same as a missing one, so it
    // learns nothing about it.
    let (status, body) = post_json(
        lagging,
        &lestrade.plaintext,
        &format!("/v1/proposals/{queue}/approve"),
        "",
    )
    .await
    .expect("the lagging follower answers");
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["code"], "not_found", "{body}");

    // An agent's proposal to undo one, through the same follower, names an
    // original only the leader is sure to hold.
    let (status, body) = post_json(
        lagging,
        &holmes.plaintext,
        "/v1/proposals",
        &format!(
            r#"{{"kind":"undo","of":{},"reason":"drill"}}"#,
            ids["cache"]
        ),
    )
    .await
    .expect("the lagging follower answers");
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["state"], "pending", "{body}");

    let decided = nodes[leader].council.desired_state().await;
    for (app, state) in [
        ("web", "undone"),
        ("api", "rejected"),
        ("db", "withdrawn"),
        ("queue", "pending"),
    ] {
        let proposal = decided.proposals.get(id(ids[app])).unwrap();
        assert_eq!(proposal.state.name(), state, "{app}");
    }
    assert_eq!(
        decided.apps[&AppId::new("web", "shop")].replicas,
        reliaburger::config::Replicas::Fixed(1),
        "the undo put web back"
    );

    // The leader decided, as whoever asked the lagging follower.
    for (action, token) in [
        ("proposal.applied", "watson"),
        ("proposal.rejected", "watson"),
        ("proposal.withdrawn", "holmes"),
        ("proposal.undone", "watson"),
    ] {
        let records = audit_records(&nodes[leader], &operator.plaintext, action).await;
        assert!(
            !records.is_empty()
                && records
                    .iter()
                    .all(|record| record["details"]["token_name"] == token),
            "{action} names {token}: {records:#?}"
        );
    }
    fixture.root.cancel();
}

/// A browser's request to one node: the status, the page, and the session
/// cookie it set, if any. Redirects aren't followed, so a decision's 303
/// is visible.
async fn browse(
    node: &WiredNode,
    method: reqwest::Method,
    path: &str,
    cookie: Option<&str>,
    form: &[(&str, &str)],
) -> (u16, String, Option<String>) {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut body = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in form {
        body.append_pair(name, value);
    }
    let mut request = client
        .request(method, format!("http://127.0.0.1:{}{path}", node.api_port))
        .header("accept", "text/html")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body.finish())
        .timeout(Duration::from_secs(30));
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    let response = request.send().await.expect("the node answers");
    let status = response.status().as_u16();
    let set = response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::to_string);
    (status, response.text().await.unwrap_or_default(), set)
}

/// #1682: the dashboard's approve button acts only on the council leader.
/// A browser session lives on the node that issued it, so a follower can't
/// forward one: its page says to decide on the leader and shows no form,
/// and a form posted there anyway changes nothing. On the leader the form
/// applies the proposal, as the person whose token the session came from.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn the_dashboard_decides_a_proposal_on_the_leader_only() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_node(720, vec![], false, Some(operator.token.clone()))
            .await,
    ];
    for index in 721..723 {
        let seed = fixture.gossip(720);
        nodes.push(
            fixture
                .start_node(index, vec![seed], false, Some(operator.token.clone()))
                .await,
        );
    }
    let (leader, followers) = settled_roles(&nodes).await;
    let mut holmes = reliaburger::sesame::token::create_token(
        "holmes",
        reliaburger::sesame::types::ApiRole::Deployer,
        reliaburger::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["shop".to_string()]),
        },
        None,
    )
    .unwrap();
    holmes.token.kind = reliaburger::sesame::types::TokenKind::Agent;
    grant(&nodes, &holmes.token).await;
    let bob = reliaburger::sesame::token::create_token(
        "bob",
        reliaburger::sesame::types::ApiRole::Deployer,
        Default::default(),
        None,
    )
    .unwrap();
    grant(&nodes, &bob.token).await;

    let web = reliaburger::meat::AppId::new("web", "shop");
    let spec: reliaburger::config::app::AppSpec =
        toml::from_str("image = \"web:v1\"\nreplicas = 1\nnamespace = \"shop\"").unwrap();
    nodes[leader]
        .council
        .write(RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(spec),
        })
        .await
        .unwrap();
    let (status, body) = post_json(
        &nodes[leader],
        &holmes.plaintext,
        "/v1/proposals",
        r#"{"kind":"scale","namespace":"shop","app":"web","replicas":2,"reason":"dashboard drill"}"#,
    )
    .await
    .expect("the leader answers");
    assert_eq!(status, 201, "{body}");
    let id = body["id"].as_u64().unwrap();
    let page = format!("/ui/proposal/{id}");
    let approve = format!("/ui/proposal/{id}/approve");

    // Bob logs in on a follower: the page says where to decide, and a form
    // posted there anyway changes nothing.
    let follower = &nodes[followers[0]];
    let (status, _, cookie) = browse(
        follower,
        reqwest::Method::POST,
        "/ui/session",
        None,
        &[("token", &bob.plaintext)],
    )
    .await;
    assert_eq!(status, 303);
    let cookie = cookie.expect("a session cookie");
    let mut html = String::new();
    wait_until(
        "the follower serves the proposal",
        Duration::from_secs(30),
        async || {
            let (status, text, _) =
                browse(follower, reqwest::Method::GET, &page, Some(&cookie), &[]).await;
            html = text;
            status == 200
        },
    )
    .await;
    assert!(html.contains("isn't the council leader"), "{html}");
    assert!(!html.contains("<form"), "{html}");
    let session = reliaburger::sesame::session::session_id_from_cookie_header(&cookie).unwrap();
    let csrf = reliaburger::sesame::session::csrf_token_for(session);
    let (status, html, _) = browse(
        follower,
        reqwest::Method::POST,
        &approve,
        Some(&cookie),
        &[("csrf", &csrf), ("token", &bob.plaintext)],
    )
    .await;
    assert_eq!(status, 409, "{html}");
    let pending = nodes[leader].council.desired_state().await;
    assert_eq!(
        pending.apps[&web].replicas,
        reliaburger::config::Replicas::Fixed(1)
    );

    // On the leader the same person's form applies it.
    let (status, _, cookie) = browse(
        &nodes[leader],
        reqwest::Method::POST,
        "/ui/session",
        None,
        &[("token", &bob.plaintext)],
    )
    .await;
    assert_eq!(status, 303);
    let cookie = cookie.expect("a session cookie");
    let (status, html, _) = browse(
        &nodes[leader],
        reqwest::Method::GET,
        &page,
        Some(&cookie),
        &[],
    )
    .await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains(&format!("action=\"{approve}\"")), "{html}");
    let session = reliaburger::sesame::session::session_id_from_cookie_header(&cookie).unwrap();
    let csrf = reliaburger::sesame::session::csrf_token_for(session);
    let (status, html, _) = browse(
        &nodes[leader],
        reqwest::Method::POST,
        &approve,
        Some(&cookie),
        &[("csrf", &csrf), ("token", &bob.plaintext)],
    )
    .await;
    assert_eq!(status, 303, "{html}");
    let applied = nodes[leader].council.desired_state().await;
    assert_eq!(
        applied.apps[&web].replicas,
        reliaburger::config::Replicas::Fixed(2)
    );
    let proposal = applied
        .proposals
        .get(reliaburger::proposal::ProposalId(id))
        .unwrap();
    assert_eq!(proposal.state.name(), "applied");
    fixture.root.cancel();
}

/// The faults one node holds, as its own `GET /v1/fault` lists them.
async fn local_fault_ids(node: &WiredNode, bearer: &str) -> Vec<u64> {
    let response = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{}/v1/fault", node.api_port))
        .bearer_auth(bearer)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .expect("the node answers");
    let faults: Vec<reliaburger::smoker::types::FaultSummary> =
        response.json().await.expect("a fault list");
    faults.iter().map(|fault| fault.id).collect()
}

/// #1682: a `clear_fault` approved on the dashboard clears a fault that
/// another node holds. The leader clears it there as the approver, so the
/// forwarded request carries the token the person pasted into the form,
/// as `relish proposal approve` would send its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn the_dashboard_clears_a_fault_another_node_holds() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let faults = || NodePlacement {
        test_operations: true,
        ..NodePlacement::default()
    };
    let mut nodes = vec![
        fixture
            .start_node_with(730, vec![], false, Some(operator.token.clone()), faults())
            .await,
    ];
    for index in 731..733 {
        let seed = fixture.gossip(730);
        nodes.push(
            fixture
                .start_node_with(
                    index,
                    vec![seed],
                    false,
                    Some(operator.token.clone()),
                    faults(),
                )
                .await,
        );
    }
    let (leader, followers) = settled_roles(&nodes).await;
    let holder = &nodes[followers[0]];
    let mut holmes = reliaburger::sesame::token::create_token(
        "holmes",
        reliaburger::sesame::types::ApiRole::Deployer,
        reliaburger::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["shop".to_string()]),
        },
        None,
    )
    .unwrap();
    holmes.token.kind = reliaburger::sesame::types::TokenKind::Agent;
    grant(&nodes, &holmes.token).await;

    let web = AppId::new("web", "shop");
    let spec: reliaburger::config::app::AppSpec =
        toml::from_str("image = \"web:v1\"\nreplicas = 1\nnamespace = \"shop\"").unwrap();
    nodes[leader]
        .council
        .write(RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(spec),
        })
        .await
        .unwrap();

    // A fault on web that the follower holds.
    let request = reliaburger::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: reliaburger::smoker::types::FaultType::DnsNxdomain,
        target_service: "web".to_string(),
        namespace: Some("shop".to_string()),
        target_instance: None,
        target_node: Some(holder.name.clone()),
        duration: Duration::from_secs(300),
        injected_by: String::new(),
        reason: Some("dashboard clear drill".to_string()),
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };
    let (status, injected) = post_json(
        holder,
        &operator.plaintext,
        "/v1/fault",
        &serde_json::to_string(&request).unwrap(),
    )
    .await
    .expect("the follower answers");
    assert!((200..300).contains(&status), "{status}: {injected}");
    let mut ids = Vec::new();
    wait_until(
        "the follower lists its fault",
        Duration::from_secs(30),
        async || {
            ids = local_fault_ids(holder, &operator.plaintext).await;
            !ids.is_empty()
        },
    )
    .await;
    let fault = ids[0];

    let (status, body) = post_json(
        &nodes[leader],
        &holmes.plaintext,
        "/v1/proposals",
        &serde_json::json!({
            "kind": "clear_fault",
            "fault": fault,
            "node": holder.name,
            "reason": "the drill is over",
        })
        .to_string(),
    )
    .await
    .expect("the leader answers");
    assert_eq!(status, 201, "{body}");
    let id = body["id"].as_u64().unwrap();

    // The operator approves it in the leader's dashboard.
    let (status, _, cookie) = browse(
        &nodes[leader],
        reqwest::Method::POST,
        "/ui/session",
        None,
        &[("token", &operator.plaintext)],
    )
    .await;
    assert_eq!(status, 303);
    let cookie = cookie.expect("a session cookie");
    let session = reliaburger::sesame::session::session_id_from_cookie_header(&cookie).unwrap();
    let csrf = reliaburger::sesame::session::csrf_token_for(session);
    let (status, html, _) = browse(
        &nodes[leader],
        reqwest::Method::POST,
        &format!("/ui/proposal/{id}/approve"),
        Some(&cookie),
        &[
            ("csrf", &csrf),
            ("token", &operator.plaintext),
            ("confirm", "web"),
        ],
    )
    .await;
    assert_eq!(status, 303, "{html}");
    let state = nodes[leader].council.desired_state().await;
    let proposal = state
        .proposals
        .get(reliaburger::proposal::ProposalId(id))
        .unwrap();
    assert_eq!(proposal.state.name(), "applied", "{proposal:?}");
    assert!(
        !local_fault_ids(holder, &operator.plaintext)
            .await
            .contains(&fault),
        "the follower still holds fault {fault}"
    );
    fixture.root.cancel();
}

/// #2845: an agent token with the fault grant injects a fault on a
/// follower, which checks the agent rails, the lease included, against its
/// own replica of the council's leases. Revoking the token on the leader
/// then clears the fault on the follower, and leaves a person's fault
/// alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn revoking_an_agents_chaos_token_clears_its_faults_on_every_node() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let faults = || NodePlacement {
        test_operations: true,
        ..NodePlacement::default()
    };
    let mut nodes = vec![
        fixture
            .start_node_with(740, vec![], false, Some(operator.token.clone()), faults())
            .await,
    ];
    for index in 741..743 {
        let seed = fixture.gossip(740);
        nodes.push(
            fixture
                .start_node_with(
                    index,
                    vec![seed],
                    false,
                    Some(operator.token.clone()),
                    faults(),
                )
                .await,
        );
    }
    let (leader, followers) = settled_roles(&nodes).await;
    let holder = &nodes[followers[0]];
    let mut chaos = reliaburger::sesame::token::create_token(
        "holmes-chaos",
        reliaburger::sesame::types::ApiRole::Deployer,
        reliaburger::sesame::types::TokenScope {
            apps: None,
            namespaces: Some(vec!["shop-staging".to_string()]),
        },
        Some(std::time::SystemTime::now() + Duration::from_secs(3600)),
    )
    .unwrap();
    chaos.token.kind = reliaburger::sesame::types::TokenKind::Agent;
    chaos.token.fault_grant = Some(reliaburger::sesame::types::FaultGrant {
        sponsor: "operator".to_string(),
        sponsor_principal: "token:operator".to_string(),
    });
    // In the council, where the revoke reads the grant, and in every node's
    // store, where requests authenticate.
    for token in [&operator.token, &chaos.token] {
        nodes[leader]
            .council
            .write(RaftRequest::CreateApiToken(token.clone()))
            .await
            .unwrap();
    }
    grant(&nodes, &chaos.token).await;

    for app in ["web", "api"] {
        let spec: reliaburger::config::app::AppSpec = toml::from_str(&format!(
            "image = \"{app}:v1\"\nreplicas = 1\nnamespace = \"shop-staging\""
        ))
        .unwrap();
        nodes[leader]
            .council
            .write(RaftRequest::AppSpec {
                app_id: AppId::new(app, "shop-staging"),
                spec: Box::new(spec),
            })
            .await
            .unwrap();
    }
    let dns = |app: &str| reliaburger::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: reliaburger::smoker::types::FaultType::DnsNxdomain,
        target_service: app.to_string(),
        namespace: Some("shop-staging".to_string()),
        target_instance: None,
        target_node: Some(holder.name.clone()),
        duration: Duration::from_secs(300),
        injected_by: String::new(),
        reason: Some("game day".to_string()),
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };

    // No lease yet: the follower refuses it.
    let (status, body) = post_json(
        holder,
        &chaos.plaintext,
        "/v1/fault",
        &serde_json::to_string(&dns("web")).unwrap(),
    )
    .await
    .expect("the leader answers");
    assert_eq!(status, 403, "{body}");

    let (status, body) = post_json(
        &nodes[leader],
        &chaos.plaintext,
        "/v1/leases",
        &serde_json::json!({
            "target": {"kind": "namespace", "namespace": "shop-staging"},
            "purpose": "game day",
            "ttl_seconds": 900,
        })
        .to_string(),
    )
    .await
    .expect("the leader answers");
    assert_eq!(status, 200, "{body}");
    // The holder sees the lease once its replica has it.
    let mut injected = (0, serde_json::Value::Null);
    wait_until(
        "the agent's fault lands on the follower",
        Duration::from_secs(30),
        async || {
            injected = post_json(
                holder,
                &chaos.plaintext,
                "/v1/fault",
                &serde_json::to_string(&dns("web")).unwrap(),
            )
            .await
            .unwrap_or((0, serde_json::Value::Null));
            injected.0 == 200
        },
    )
    .await;
    let (status, body) = post_json(
        holder,
        &operator.plaintext,
        "/v1/fault",
        &serde_json::to_string(&dns("api")).unwrap(),
    )
    .await
    .expect("the follower answers");
    assert_eq!(status, 200, "{body}");
    assert_eq!(local_fault_ids(holder, &operator.plaintext).await.len(), 2);

    let (status, body) = post_json(
        &nodes[leader],
        &operator.plaintext,
        "/v1/token/revoke",
        &serde_json::json!({"name": "holmes-chaos"}).to_string(),
    )
    .await
    .expect("the leader answers");
    assert_eq!(status, 200, "{body}");
    let response = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{}/v1/fault", holder.api_port))
        .bearer_auth(&operator.plaintext)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .expect("the follower answers");
    let left: Vec<reliaburger::smoker::types::FaultSummary> =
        response.json().await.expect("a fault list");
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].target_service, "api");
    assert_eq!(left[0].injected_by, "operator");
    fixture.root.cancel();
}

/// `GET /v1/cluster/nodes` on `node`, as `relish nodes` asks it, or `None`
/// while the node can't answer.
async fn listed_nodes(
    node: &WiredNode,
    bearer: &str,
) -> Option<Vec<reliaburger::bun::agent::NodeStatus>> {
    reqwest::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/v1/cluster/nodes",
            node.api_port
        ))
        .bearer_auth(bearer)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()
}

/// #2164: a council voter that shuts down cleanly announces a graceful
/// leave, which is usually a reboot. `relish nodes` keeps listing it as a
/// `left` voter, also after gossip reaps its Left entry a minute later,
/// rather than dropping it while the council still counts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_voter_that_shut_down_cleanly_stays_listed_as_left() {
    assert!(cluster_tests_enabled());
    let operator = admin_token("operator");
    let mut fixture = Fixture::new();
    let mut nodes = vec![
        fixture
            .start_racked_node(720, vec![], operator.token.clone(), "a")
            .await,
    ];
    for (index, rack) in [(721, "b"), (722, "c")] {
        let seed = fixture.gossip(720);
        nodes.push(
            fixture
                .start_racked_node(index, vec![seed], operator.token.clone(), rack)
                .await,
        );
    }
    let (leader, [stopped, _]) = settled_roles(&nodes).await;
    let name = nodes[stopped].name.clone();

    // Cancelling a node's token runs gossip's graceful leave, as a clean
    // shutdown of `bun` does.
    kill(&nodes[stopped]).await;
    let row = async || {
        listed_nodes(&nodes[leader], &operator.plaintext)
            .await
            .and_then(|rows| rows.into_iter().find(|row| row.node_id == name))
    };
    wait_until(
        "the stopped voter listed as a left council member",
        Duration::from_secs(30),
        async || {
            row()
                .await
                .is_some_and(|row| row.state == "left" && row.is_council)
        },
    )
    .await;

    // Gossip reaps a Left member after its 60 s cleanup timeout; the listing
    // must not lose it then.
    tokio::time::sleep(Duration::from_secs(75)).await;
    let listed = row().await;
    assert!(
        listed
            .as_ref()
            .is_some_and(|row| row.state == "left" && row.is_council),
        "{name} after gossip reaped it: {listed:?}"
    );
    fixture.root.cancel();
}

/// #2241: relish's context lists every node's API. In the 0.3.2 Wyse lab
/// the node it asked, which also led, lost power, and every command failed
/// until it came back, though the survivors had elected a new leader. With
/// that node killed here, the context passes over it to the next node that
/// listens, and that node answers `relish nodes` and `relish council` with
/// the new leader.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_context_whose_first_node_is_down_reaches_the_cluster_through_the_next() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let mut fixture = Fixture::new();
    let operator = admin_token("context-endpoints");
    let mut nodes = vec![
        fixture
            .start_node(500, vec![], true, Some(operator.token.clone()))
            .await,
    ];
    for index in 501..503 {
        let seed = fixture.gossip(500);
        nodes.push(
            fixture
                .start_node(index, vec![seed], true, Some(operator.token.clone()))
                .await,
        );
    }
    let (leader, others) = settled_roles(&nodes).await;
    let api = |index: usize| format!("http://127.0.0.1:{}", nodes[index].api_port);
    // The managed context insists on HTTPS; these in-process nodes serve
    // plain HTTP on loopback, and choosing an endpoint doesn't look at the
    // scheme, so the context here is only ever asked to choose.
    let context = reliaburger::relish::local_context::LocalContext {
        schema: 1,
        owner: "bare-metal/failover".to_string(),
        endpoint: api(leader),
        other_endpoints: others.iter().map(|&index| api(index)).collect(),
        last_answered: None,
        token: operator.plaintext.clone(),
        ca_cert: fixture.data.path().join("root-ca.crt"),
        service_endpoints: Default::default(),
    };

    kill(&nodes[leader]).await;
    let successor = wait_for_leader(&nodes, &others, Duration::from_secs(60)).await;

    let choice = tokio::task::spawn_blocking(move || {
        context.choose_endpoint(reliaburger::relish::local_context::probe_endpoint)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(choice.endpoint, api(others[0]));
    assert_eq!(choice.passed_over.len(), 1);
    assert_eq!(choice.passed_over[0].endpoint, api(leader));

    let client = reliaburger::relish::client::BunClient::new_with_token(
        &choice.endpoint,
        Some(&operator.plaintext),
    );
    let successor_name = nodes[successor].name.clone();
    wait_until(
        "the node relish fell over to names the new leader",
        Duration::from_secs(30),
        async || {
            client
                .council()
                .await
                .is_ok_and(|council| council.leader.as_deref() == Some(successor_name.as_str()))
        },
    )
    .await;
    let listed = client.nodes().await.unwrap();
    for &survivor in &others {
        assert!(
            listed
                .iter()
                .any(|node| node.node_id == nodes[survivor].name && node.state == "alive"),
            "{listed:?}"
        );
    }
    fixture.root.cancel();
}

/// A node whose freshly leased port is already bound when it starts moves to
/// a fresh block. On macOS a child spawned while the lease checked its block
/// can keep one of those ports for its lifetime (#2597); the socket held
/// here stands in for that child.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_node_whose_new_port_block_is_taken_starts_on_a_fresh_one() {
    assert!(cluster_tests_enabled());
    let mut fixture = Fixture::new();
    let taken = fixture.lease(800);
    let _holder = std::net::UdpSocket::bind(local(taken)).unwrap();

    let node = fixture.start_node(800, vec![], false, None).await;

    let moved = fixture.gossip_port(800);
    assert_ne!(moved, taken, "the node kept the taken block");
    assert_eq!(node.api_port, moved + 3);
}

/// A node whose ports the test has already read never moves: a peer may
/// have been given its address. It fails as it always did.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
#[should_panic(expected = "cannot start wired node fo801")]
async fn a_node_whose_address_was_handed_out_keeps_its_block() {
    assert!(cluster_tests_enabled());
    let mut fixture = Fixture::new();
    let seed = fixture.gossip(801);
    let _holder = std::net::UdpSocket::bind(seed).unwrap();

    fixture.start_node(801, vec![], false, None).await;
}

/// One node's failover address loops, with a recording fake for the kernel
/// and the wire, as Bun runs them with the real layer (#2109).
struct AddressNode {
    layer: Arc<reliaburger::address::layer::RecordingLayer>,
    handover: reliaburger::bun::addresses::HandoverHandle,
    holder: tokio::task::JoinHandle<()>,
}

fn front_address() -> reliaburger::address::AddressNetwork {
    "192.168.77.50/24".parse().unwrap()
}

/// Start the leader loop and the holder loop on `node`, on a fake segment
/// where the node's own address is `192.168.77.<index>`.
fn start_address_loops(node: &WiredNode, index: u8) -> AddressNode {
    use reliaburger::address::layer::{InterfaceAddress, RecordingLayer};
    use reliaburger::bun::addresses::{
        HolderSettings, HolderTask, HttpLeaderLink, run_address_leader, spawn_address_holder,
    };
    tokio::spawn(run_address_leader(
        Arc::clone(&node.council),
        NodeId(node.name.clone()),
        node.shutdown.clone(),
    ));
    let layer = Arc::new(RecordingLayer::new(vec![InterfaceAddress {
        interface: "fake0".into(),
        address: format!("192.168.77.{index}").parse().unwrap(),
        prefix: 24,
        managed: false,
    }]));
    let link = HttpLeaderLink::new(
        reliaburger::cluster::ClusterHttp::plaintext()
            .with_bearer(Some(RETIREMENT_SERVICE_TOKEN.to_string())),
        node.metrics_rx.clone(),
        node.directory_rx.clone(),
        // The API port is two above the Raft port in a wired node's block.
        2,
    );
    // The holder gets a token of its own, so a test can crash it (abort,
    // no handover) or stop it (handover) apart from the node.
    let (handover, holder) = spawn_address_holder(
        HolderTask::new(
            HolderSettings::new(NodeId(node.name.clone())),
            link,
            Arc::clone(&layer),
        ),
        CancellationToken::new(),
    );
    AddressNode {
        layer,
        handover,
        holder,
    }
}

/// The nodes whose fake interface has the address now.
fn holding(addresses: &[AddressNode]) -> Vec<usize> {
    (0..addresses.len())
        .filter(|index| addresses[*index].layer.is_present(front_address().address))
        .collect()
}

/// Wait until exactly one node other than `not` has the address, checking
/// every 100 ms that no two ever have it at once. Returns the node and how
/// long it took.
async fn wait_for_new_holder(
    addresses: &[AddressNode],
    not: &[usize],
    within: Duration,
) -> (usize, Duration) {
    let started = tokio::time::Instant::now();
    loop {
        let now = holding(addresses);
        assert!(
            now.len() <= 1,
            "two nodes hold the address at once: {now:?}"
        );
        if let [one] = now.as_slice()
            && !not.contains(one)
        {
            return (*one, started.elapsed());
        }
        assert!(
            started.elapsed() < within,
            "no new holder within {within:?}; holding: {now:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn address_generation(nodes: &[WiredNode], among: &[usize]) -> u64 {
    let leader = wait_for_leader(nodes, among, Duration::from_secs(30)).await;
    nodes[leader]
        .council
        .read_desired(|desired| {
            desired
                .addresses
                .records
                .values()
                .next()
                .map(|record| record.generation)
                .unwrap_or_default()
        })
        .await
}

/// #2109: five nodes share one failover address. Exactly one node holds it
/// at every sample, and it moves within the budget when its holder crashes
/// (the lease runs out), when its holder hands it over (at once), and when
/// the holder that was also the leader crashes (an election, then the
/// lease). Generations only go up.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn a_failover_address_has_one_holder_through_crashes_handovers_and_a_leader_loss() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let mut fixture = Fixture::new();
    const N: usize = 5;
    let mut nodes = Vec::with_capacity(N);
    nodes.push(fixture.start_node(110, vec![], false, None).await);
    for index in 111..(110 + N) {
        let seed = fixture.gossip(110);
        nodes.push(fixture.start_node(index, vec![seed], false, None).await);
    }
    let mut alive: Vec<usize> = (0..N).collect();
    wait_until("five settled voters", Duration::from_secs(90), async || {
        settled_voters(&pick(&nodes, &alive)).is_some_and(|voters| voters.len() == N)
    })
    .await;
    let addresses: Vec<AddressNode> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| start_address_loops(node, 11 + index as u8))
        .collect();
    write_through_leader(
        &nodes,
        &alive,
        RaftRequest::Address(Box::new(reliaburger::address::AddressChange::Declare {
            name: "front".parse().unwrap(),
            spec: reliaburger::address::AddressSpec {
                network: front_address(),
                serves: reliaburger::address::AddressPurpose::Ingress,
            },
        })),
    )
    .await;
    let (first, took) = wait_for_new_holder(&addresses, &[], Duration::from_secs(30)).await;
    eprintln!("{} took the address in {took:?}", nodes[first].name);
    let leader = wait_for_leader(&nodes, &alive, Duration::from_secs(30)).await;
    assert_ne!(first, leader, "the leader prefers another node");
    let mut generation = address_generation(&nodes, &alive).await;

    // 1. The holder crashes: no handover, its address stays until the
    //    lifetime runs out, and the leader waits out the lease.
    addresses[first].holder.abort();
    kill(&nodes[first]).await;
    alive.retain(|index| *index != first);
    let (second, took) = wait_for_new_holder(&addresses, &[first], Duration::from_secs(15)).await;
    eprintln!("after a crash, {} took it in {took:?}", nodes[second].name);
    let next = address_generation(&nodes, &alive).await;
    assert!(next > generation, "generation {next} after {generation}");
    generation = next;

    // 2. The holder hands it over: drain, remove, release, and the next node
    //    takes it at once, without waiting out a lease.
    addresses[second]
        .handover
        .hand_over(
            reliaburger::address::ReleaseReason::Stopping,
            Duration::from_secs(10),
        )
        .await;
    let (third, took) =
        wait_for_new_holder(&addresses, &[first, second], Duration::from_secs(5)).await;
    eprintln!(
        "after a handover, {} took it in {took:?}",
        nodes[third].name
    );
    let next = address_generation(&nodes, &alive).await;
    assert!(next > generation, "generation {next} after {generation}");
    generation = next;

    // 3. The address moves to the leader by hand, then the leader crashes:
    //    a new leader waits the whole lease from its election, then grants.
    let leader = wait_for_leader(&nodes, &alive, Duration::from_secs(30)).await;
    write_through_leader(
        &nodes,
        &alive,
        RaftRequest::Address(Box::new(reliaburger::address::AddressChange::RequestMove {
            name: "front".parse().unwrap(),
            to: Some(NodeId(nodes[leader].name.clone())),
        })),
    )
    .await;
    let (moved, _) =
        wait_for_new_holder(&addresses, &[first, second, third], Duration::from_secs(15)).await;
    assert_eq!(moved, leader, "a move by hand goes to the node it names");
    addresses[leader].holder.abort();
    kill(&nodes[leader]).await;
    alive.retain(|index| *index != leader);
    let (last, took) = wait_for_new_holder(
        &addresses,
        &[first, second, leader],
        Duration::from_secs(25),
    )
    .await;
    eprintln!(
        "after the leader-holder crashed, {} took it in {took:?}",
        nodes[last].name
    );
    let next = address_generation(&nodes, &alive).await;
    assert!(next > generation, "generation {next} after {generation}");
}

/// How long after a leader change a controller's event stream must carry
/// events again: the soak's bound for your own controllers (#3220).
const EVENT_STREAM_RESUME: Duration = Duration::from_secs(120);

/// Follow `node`'s `/v1/events?follow=true` the way a controller does: each
/// event's message arrives on the channel, and `None` once the stream ends.
fn follow_events(node: &WiredNode) -> tokio::sync::mpsc::UnboundedReceiver<Option<String>> {
    use futures_util::StreamExt as _;
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let url = format!("http://127.0.0.1:{}/v1/events?follow=true", node.api_port);
    tokio::spawn(async move {
        let response = reqwest::Client::new()
            .get(url)
            .send()
            .await
            .expect("the event stream opens");
        assert!(response.status().is_success(), "{}", response.status());
        let mut decoder = reliaburger::ketchup::sse::SseDecoder::default();
        let mut body = response.bytes_stream();
        while let Some(Ok(chunk)) = body.next().await {
            for frame in decoder.push(&chunk) {
                if let Ok(event) =
                    serde_json::from_str::<reliaburger::bun::events::ClusterEvent>(&frame.data)
                    && sender.send(Some(event.message)).is_err()
                {
                    return;
                }
            }
        }
        let _ = sender.send(None);
    });
    receiver
}

/// Record an event on `node` whose message is `marker`.
async fn record_marker(node: &WiredNode, marker: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    node.event_store.write().await.record(
        now,
        reliaburger::bun::events::EventKind::Operation,
        reliaburger::bun::events::EventSeverity::Info,
        None,
        None,
        None,
        marker.to_string(),
    );
}

/// Read `stream` until every one of `markers` has arrived, by `deadline`.
/// The error names what's missing, or that the stream ended.
async fn wait_for_markers(
    stream: &mut tokio::sync::mpsc::UnboundedReceiver<Option<String>>,
    markers: &[&str],
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    let mut missing: BTreeSet<&str> = markers.iter().copied().collect();
    while !missing.is_empty() {
        match tokio::time::timeout_at(deadline, stream.recv()).await {
            Ok(Some(Some(message))) => {
                missing.remove(message.as_str());
            }
            Ok(Some(None) | None) => {
                return Err(format!(
                    "the event stream ended; still waiting for {missing:?}"
                ));
            }
            Err(_) => return Err(format!("the event stream didn't carry {missing:?} in time")),
        }
    }
    Ok(())
}

/// #3220: a controller follows `/v1/events?follow=true` on the node it runs
/// on, which merges every member's events. A leader change must leave that
/// stream carrying every survivor's events, within the soak's bound and
/// without the controller having to open it again: the node it asked serves
/// it, not the leader.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn an_event_stream_on_a_follower_carries_every_survivors_events_after_a_leader_change() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let mut fixture = Fixture::new();
    let mut nodes = vec![fixture.start_node(100, vec![], true, None).await];
    for index in 101..103 {
        let seed = fixture.gossip(100);
        nodes.push(fixture.start_node(index, vec![seed], true, None).await);
    }
    let (leader, [watcher, other]) = settled_roles(&nodes).await;
    let mut stream = follow_events(&nodes[watcher]);

    // Every member's feed is open before the kill. The stream opens its
    // members' feeds on its first pass and an event recorded before a feed
    // opens isn't sent, so record a fresh pair until one lands whole.
    wait_until(
        "the stream carries every member's events",
        Duration::from_secs(30),
        async || {
            record_marker(&nodes[leader], "before-leader").await;
            record_marker(&nodes[other], "before-other").await;
            let within = tokio::time::Instant::now() + Duration::from_secs(3);
            match wait_for_markers(&mut stream, &["before-leader", "before-other"], within).await {
                Ok(()) => true,
                Err(error) if error.contains("ended") => panic!("{error}"),
                Err(_) => false,
            }
        },
    )
    .await;

    let killed_at = tokio::time::Instant::now();
    kill(&nodes[leader]).await;
    let new_leader = wait_for_leader(&nodes, &[watcher, other], Duration::from_secs(90)).await;
    eprintln!(
        "{} took over from {} in {:?}",
        nodes[new_leader].name,
        nodes[leader].name,
        killed_at.elapsed()
    );
    record_marker(&nodes[other], "after-other").await;
    record_marker(&nodes[watcher], "after-watcher").await;
    wait_for_markers(
        &mut stream,
        &["after-other", "after-watcher"],
        killed_at + EVENT_STREAM_RESUME,
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    eprintln!(
        "the same stream carried both survivors' events {:?} after the kill",
        killed_at.elapsed()
    );

    fixture.root.cancel();
    tokio::time::sleep(Duration::from_millis(500)).await;
}
