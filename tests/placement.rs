//! Binary-driven integration tests for cluster scheduling (Stage 4 W6,
//! L1). Three real nodes: gossip + Raft + reporting + a real BunAgent
//! (ProcessGrill) + the HTTP API + the leader scheduler, membership
//! refresher, and placement reconciler — the exact wiring `bun --cluster`
//! runs. Apply an app on one node; assert replicas spread across the
//! cluster.
//!
//! Each test leases its nodes' ports with `reserve_port_block_lease` and
//! holds them until it ends, so these tests can run beside each other and
//! beside the other cluster suites or another worktree's run (#744).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reliaburger::bun::agent::ClusterHandle;
use reliaburger::bun::api::NodeMembershipInfo;
use reliaburger::relish::client::BunClient;
use tokio::sync::{RwLock, mpsc, watch};
use tokio_util::sync::CancellationToken;

#[path = "support/cluster.rs"]
mod cluster_support;
use cluster_support::{MembershipSource, WiredNode, WiredNodeOptions, local, start_wired_node};
#[path = "support/bun_process.rs"]
mod bun_process;
#[path = "support/process_scratch.rs"]
mod process_scratch;
use bun_process::{PortBlockReservation, reserve_port_block_lease};

/// Ports per node: gossip, +1 Raft, +2 reporting, +3 API.
const PORTS_PER_NODE: u16 = 4;

/// One leased block for a three-node test cluster: node `n` (0, 1 or 2)
/// starts at `base + 4n`. The test holds it until it ends, so no other
/// fixture on the host (a test beside it, another suite, another
/// worktree's run) binds these ports, including a stopped node's ports
/// while it restarts (#744).
fn lease_cluster_ports() -> PortBlockReservation {
    reserve_port_block_lease(3 * PORTS_PER_NODE)
}

/// How often `wait_until` re-checks its condition in this binary.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

async fn wait_until(timeout: Duration, cond: impl FnMut() -> bool) -> bool {
    cluster_support::wait_until(timeout, POLL_INTERVAL, cond).await
}

/// A fully wired node: everything `bun --cluster` starts, on one host
/// with per-node port blocks (gossip, +1 raft, +2 reporting, +3 API).
struct Node {
    name: String,
    client: BunClient,
    handle: ClusterHandle,
    thinks_leader: watch::Receiver<bool>,
    membership_table: Arc<RwLock<Vec<NodeMembershipInfo>>>,
    token_store: Option<reliaburger::sesame::auth::TokenStore>,
    rollup_store: Arc<RwLock<reliaburger::mayo::rollup_store::RollupStore>>,
    _wired: WiredNode,
}

#[derive(Clone)]
struct NodeFaultAuth {
    token: reliaburger::sesame::types::ApiToken,
    plaintext: String,
}

impl NodeFaultAuth {
    /// A fresh unscoped admin token, shared by every node in the test cluster.
    fn admin(name: &str) -> Self {
        let created = reliaburger::sesame::token::create_token(
            name,
            reliaburger::sesame::types::ApiRole::Admin,
            reliaburger::sesame::types::TokenScope::default(),
            None,
        )
        .unwrap();
        Self {
            token: created.token,
            plaintext: created.plaintext,
        }
    }
}

/// Cut `node` off from `peers` on the gossip and Raft transports, sending
/// the request to `node` itself. Retries (bounded) only the leader's exact
/// "stable current council membership" refusal, in case the self-healing
/// loop moves membership between the caller's wait and the request.
async fn partition(
    node: &Node,
    peers: &[String],
) -> Result<reliaburger::smoker::types::FaultSummary, reliaburger::relish::RelishError> {
    inject_node_fault_once_council_settles(
        node,
        &reliaburger::smoker::types::FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type: reliaburger::smoker::types::FaultType::CouncilPartition {
                peers: peers.to_vec(),
            },
            target_service: String::new(),
            namespace: None,
            target_instance: None,
            target_node: Some(node.name.clone()),
            duration: Duration::from_secs(60),
            injected_by: String::new(),
            reason: None,
            include_leader: true,
            override_safety: false,
            acknowledged: true,
        },
    )
    .await
}

async fn start_node(
    name: &str,
    gossip_port: u16,
    seeds: Vec<SocketAddr>,
    shutdown: &CancellationToken,
) -> Node {
    start_node_with_auth(name, gossip_port, seeds, shutdown, None).await
}

async fn start_node_with_auth(
    name: &str,
    gossip_port: u16,
    seeds: Vec<SocketAddr>,
    shutdown: &CancellationToken,
    auth: Option<NodeFaultAuth>,
) -> Node {
    start_node_with(
        name,
        gossip_port,
        seeds,
        shutdown,
        auth,
        NodeSetup::default(),
    )
    .await
}

async fn start_labelled_node(
    name: &str,
    gossip_port: u16,
    seeds: Vec<SocketAddr>,
    shutdown: &CancellationToken,
    labels: &[(&str, &str)],
) -> Node {
    labelled_node(name, gossip_port, seeds, shutdown, labels, false).await
}

/// Bring a stopped labelled node back on its old data directory, the way
/// `systemctl restart bun` does.
async fn restart_labelled_node(
    name: &str,
    gossip_port: u16,
    seeds: Vec<SocketAddr>,
    shutdown: &CancellationToken,
    labels: &[(&str, &str)],
) -> Node {
    labelled_node(name, gossip_port, seeds, shutdown, labels, true).await
}

async fn labelled_node(
    name: &str,
    gossip_port: u16,
    seeds: Vec<SocketAddr>,
    shutdown: &CancellationToken,
    labels: &[(&str, &str)],
    keep_data_dir: bool,
) -> Node {
    let labels = labels
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    let setup = NodeSetup {
        labels,
        keep_data_dir,
        ..NodeSetup::default()
    };
    start_node_with(name, gossip_port, seeds, shutdown, None, setup).await
}

/// What a test node starts with beyond its ports and seeds.
struct NodeSetup {
    /// Node labels, for placement constraints.
    labels: std::collections::BTreeMap<String, String>,
    /// Come back on an earlier run's data directory.
    keep_data_dir: bool,
    /// When a report counts as stale.
    stale_report_timeout_secs: u64,
    /// How long the leader holds a stale node's placements; `None` uses
    /// the node default.
    stale_node_grace: Option<Duration>,
    /// Run the process runtime, which runs no containers (#914).
    process_only: bool,
    /// Most voters the council seats; `None` keeps Bun's default.
    council_size_cap: Option<usize>,
    /// Where the node keeps its data, when not this process's scratch
    /// directory (a Btrfs filesystem, for #657's exit test on Btrfs).
    data_root: Option<std::path::PathBuf>,
    /// The node's certificate, for a cluster with node certificates
    /// (#3181): its API speaks TLS, and the test's client trusts `ca_pem`.
    node_certificate: Option<NodeCertificate>,
    /// Release leaving instances through the leader, as a runc node with
    /// eBPF does (#3275). Needs `node_certificate`, fault auth (the
    /// service token) and `process_only`.
    producer_release: bool,
}

/// A node's certificate, and the CAs a client checks it against.
struct NodeCertificate {
    identity: reliaburger::sesame::identity_store::NodeIdentity,
    ca_pem: String,
}

impl Default for NodeSetup {
    fn default() -> Self {
        Self {
            labels: Default::default(),
            keep_data_dir: false,
            stale_report_timeout_secs: 30,
            stale_node_grace: None,
            process_only: false,
            council_size_cap: None,
            data_root: None,
            node_certificate: None,
            producer_release: false,
        }
    }
}

/// Where this test process keeps its wired nodes' data: one directory per
/// node, named after it, removed when the process exits (#3039).
///
/// Nodes used to keep their data in `$TMPDIR/rb-placement-<name>-<port>`,
/// which nothing removed. A restart test stops a node and starts it again
/// on the same directory, so the directory has to outlive the node, and
/// nextest's process per test makes the process's exit the test's end.
fn data_root() -> &'static std::path::Path {
    process_scratch::process_root()
}

async fn start_node_with(
    name: &str,
    gossip_port: u16,
    seeds: Vec<SocketAddr>,
    shutdown: &CancellationToken,
    auth: Option<NodeFaultAuth>,
    setup: NodeSetup,
) -> Node {
    let NodeSetup {
        labels,
        keep_data_dir,
        stale_report_timeout_secs,
        stale_node_grace,
        process_only,
        council_size_cap,
        data_root: node_data_root,
        node_certificate,
        producer_release,
    } = setup;
    let wired = start_wired_node(WiredNodeOptions {
        name: name.to_string(),
        gossip_port,
        seeds,
        shutdown: shutdown.clone(),
        data_root: node_data_root.unwrap_or_else(|| data_root().to_path_buf()),
        stale_report_timeout_secs,
        stale_node_grace,
        metrics_rollup: Some(Duration::from_millis(500)),
        // Fast learning period so the test doesn't wait long.
        scheduler: Some(reliaburger::config::node::ReconstructionSection {
            report_threshold_percent: 95,
            learning_period_timeout_secs: 2,
            large_cluster_timeout_secs: 4,
            large_cluster_node_count: 5000,
        }),
        lease_reaper: true,
        membership: MembershipSource::Gossip,
        service_identity: auth
            .as_ref()
            .map(|_| "placement-test-internal-service-identity".to_string()),
        operator_token: auth.as_ref().map(|auth| auth.token.clone()),
        fault_injection: auth.is_some(),
        labels,
        keep_data_dir,
        task_arrays: None,
        task_arrays_on_agent_budget: None,
        process_only,
        council_size_cap,
        node_identity: node_certificate
            .as_ref()
            .map(|certificate| certificate.identity.clone()),
        producer_release,
    })
    .await;

    let token = auth.as_ref().map(|auth| auth.plaintext.as_str());
    let client = match &node_certificate {
        Some(certificate) => BunClient::new_with_ca(
            &format!("https://127.0.0.1:{}", wired.api_port),
            token,
            certificate.ca_pem.as_bytes(),
        )
        .unwrap(),
        None => BunClient::new_with_token(&format!("http://127.0.0.1:{}", wired.api_port), token),
    };
    for _ in 0..40 {
        if client.health().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The agent owns the real `ClusterHandle`; rebuild a thin stand-in for
    // the test's own council and partition checks.
    Node {
        name: name.to_string(),
        client,
        handle: ClusterHandle {
            local_node_id: reliaburger::meat::NodeId::new(name),
            membership_rx: wired.membership_rx.clone(),
            raft_metrics_rx: None,
            council: Some(Arc::clone(&wired.council)),
            snapshot_rx: mpsc::channel(1).1,
            report_wake: Default::default(),
            wrapping_ikm: None,
            partition_blocklists: wired.partition_blocklists.clone(),
            crl_handle: Default::default(),
        },
        thinks_leader: wired.thinks_leader.clone(),
        membership_table: Arc::clone(&wired.membership_table),
        token_store: wired.token_store.clone(),
        rollup_store: Arc::clone(&wired.rollup_store),
        _wired: wired,
    }
}

/// Total instances across all three nodes' `/v1/status`.
async fn total_instances(nodes: &[&Node]) -> usize {
    let mut total = 0;
    for node in nodes {
        if let Ok(statuses) = node.client.status().await {
            total += statuses.iter().filter(|s| s.app_name == "web").count();
        }
    }
    total
}

/// How many distinct nodes are running at least one "web" instance.
async fn nodes_running_web(nodes: &[&Node]) -> usize {
    let mut count = 0;
    for node in nodes {
        if let Ok(statuses) = node.client.status().await
            && statuses.iter().any(|s| s.app_name == "web")
        {
            count += 1;
        }
    }
    count
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn apply_on_any_node_places_across_the_cluster() {
    let shutdown = CancellationToken::new();

    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("p1", base, vec![], &shutdown).await;
    let n2 = start_node("p2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("p3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];

    // Wait for a leader to emerge and reports to arrive (the scheduler
    // needs capacity data before it can place).
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await; // let reports land

    // Apply a 3-replica app. Bound the call so a hung stream can't
    // wedge the test; the deploy proceeds asynchronously regardless.
    let config = reliaburger::config::Config::parse(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 3
    "#,
    )
    .unwrap();
    // Apply via a follower to also exercise leader-forwarding, then wait
    // for each node's reconciler to start its share — three instances
    // spread across three distinct nodes. Under load a single apply can
    // race leadership/forwarding and be dropped, so re-apply periodically:
    // the spec is desired state, so re-applying is idempotent.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let mut spread = false;
    let mut last_apply: Option<tokio::time::Instant> = None;
    while tokio::time::Instant::now() < deadline {
        if total_instances(&nodes).await == 3 && nodes_running_web(&nodes).await == 3 {
            spread = true;
            break;
        }
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let applier = nodes
                .iter()
                .find(|n| !*n.thinks_leader.borrow())
                .or_else(|| nodes.first())
                .expect("at least one node");
            let _ =
                tokio::time::timeout(Duration::from_secs(15), applier.client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    if !spread {
        // Diagnostics: has the spec reached Raft, and has the leader
        // produced placements?
        for n in &nodes {
            if let Some(council) = &n.handle.council {
                let ds = council.desired_state().await;
                eprintln!(
                    "node {}: leader={} apps={:?} placements={:?}",
                    n.name,
                    *n.thinks_leader.borrow(),
                    ds.apps.keys().collect::<Vec<_>>(),
                    ds.scheduling
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.len()))
                        .collect::<Vec<_>>(),
                );
            }
        }
        let placed = total_instances(&nodes).await;
        let distinct = nodes_running_web(&nodes).await;
        panic!("expected 3 instances across 3 nodes; got {placed} across {distinct}");
    }

    // Idempotency: after convergence the reconcilers must not thrash —
    // instance counts stay put across several more reconcile cycles.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        total_instances(&nodes).await,
        3,
        "reconcilers must not create extra instances once converged"
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
        let _ = &n.name;
    }
}

/// How many "web" instances are in a *live* state (not stopped/failed)
/// across all nodes. A cluster stop leaves the stopped instance in the
/// status list (terminal states are only filtered from reporting, CP6), so
/// "torn down" means no live replica, not an empty list.
async fn live_web_instances(nodes: &[&Node]) -> usize {
    let mut count = 0;
    for node in nodes {
        if let Ok(statuses) = node.client.status().await {
            count += statuses
                .iter()
                .filter(|s| {
                    s.app_name == "web"
                        && !matches!(s.state.as_str(), "stopped" | "stopping" | "failed")
                })
                .count();
        }
    }
    count
}

/// DEP2: a cluster stop clears desired state through Raft, so the app is
/// gone from every council's `desired_state()` and no reconciler resurrects
/// it on the next tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn cluster_stop_scales_to_zero_until_apply_and_delete_removes_the_app() {
    let shutdown = CancellationToken::new();

    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("s1", base, vec![], &shutdown).await;
    let n2 = start_node("s2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("s3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];

    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let config = reliaburger::config::Config::parse(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 1
    "#,
    )
    .unwrap();

    // Get the app running somewhere, re-applying idempotently under load.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let mut placed = false;
    let mut last_apply: Option<tokio::time::Instant> = None;
    while tokio::time::Instant::now() < deadline {
        if total_instances(&nodes).await >= 1 && nodes_running_web(&nodes).await >= 1 {
            placed = true;
            break;
        }
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let applier = nodes.first().expect("a node");
            let _ =
                tokio::time::timeout(Duration::from_secs(15), applier.client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(placed, "app never came up to stop");

    // Stop it through any node (exercises leader-forwarding of the delete).
    let stopper = nodes.first().expect("a node");
    tokio::time::timeout(
        Duration::from_secs(15),
        stopper.client.stop("web", "default"),
    )
    .await
    .expect("stop did not hang")
    .expect("stop succeeded");

    // Desired state clears on the leader, and it stays clear: give the
    // reconcilers several ticks to (not) resurrect the app. "Torn down"
    // means no *live* replica remains anywhere.
    let torn_down_by = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut cleared = false;
    while tokio::time::Instant::now() < torn_down_by {
        if live_web_instances(&nodes).await == 0 {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(cleared, "the stopped app was not torn down");

    // Stop keeps the spec, marked stopped, and nothing resurrects it.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let app = reliaburger::meat::AppId::new("web", "default");
    for n in &nodes {
        if let Some(council) = &n.handle.council {
            let ds = council.desired_state().await;
            assert!(
                ds.apps.contains_key(&app) && ds.stopped_apps.contains(&app),
                "node {}: stop should keep the spec and mark the app stopped",
                n.name
            );
        }
    }
    assert_eq!(
        live_web_instances(&nodes).await,
        0,
        "a reconciler resurrected the stopped app"
    );

    // Applying the same config straight away brings it back.
    tokio::time::timeout(Duration::from_secs(15), stopper.client.apply(&config))
        .await
        .expect("apply did not hang")
        .expect("apply succeeded");
    let back_by = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < back_by && live_web_instances(&nodes).await == 0 {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        live_web_instances(&nodes).await >= 1,
        "apply after stop did not start the app again"
    );

    // Delete removes it from desired state for good.
    tokio::time::timeout(
        Duration::from_secs(15),
        stopper.client.delete("web", "default"),
    )
    .await
    .expect("delete did not hang")
    .expect("delete succeeded");
    let gone_by = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < gone_by && live_web_instances(&nodes).await > 0 {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    for n in &nodes {
        if let Some(council) = &n.handle.council {
            let ds = council.desired_state().await;
            assert!(
                !ds.apps.contains_key(&app) && !ds.stopped_apps.contains(&app),
                "node {}: desired state still holds the deleted app",
                n.name
            );
        }
    }
    assert_eq!(
        live_web_instances(&nodes).await,
        0,
        "the deleted app still runs"
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
        let _ = &n.name;
    }
}

/// #2176: `relish scale` through a follower changes the spec on the
/// leader, the cluster converges on the new count, and an apply of the
/// file puts back the file's count.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_scale_through_a_follower_converges_until_the_file_is_applied_again() {
    let shutdown = CancellationToken::new();

    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("sc1", base, vec![], &shutdown).await;
    let n2 = start_node("sc2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("sc3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];

    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let config = reliaburger::config::Config::parse(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 1
    "#,
    )
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let mut last_apply: Option<tokio::time::Instant> = None;
    while tokio::time::Instant::now() < deadline && live_web_instances(&nodes).await < 1 {
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let _ = tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(live_web_instances(&nodes).await, 1, "app never came up");

    // Scale through a node that doesn't lead, so the request is forwarded
    // whole, and the leader's progress stream is relayed back.
    let follower = nodes
        .iter()
        .find(|n| !*n.thinks_leader.borrow())
        .expect("a follower");
    // A follower without gossip learns the leader's API a moment after the
    // election, and says 503 until then, having forwarded nothing.
    let leader_known_by = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let scaled = tokio::time::timeout(
            Duration::from_secs(30),
            follower.client.scale("web", "default", 3, Some(1), false),
        )
        .await
        .expect("scale did not hang");
        match scaled {
            Ok(()) => break,
            Err(reliaburger::relish::RelishError::ApiError { status: 503, .. })
                if tokio::time::Instant::now() < leader_known_by =>
            {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(error) => panic!("scale failed: {error:?}"),
        }
    }
    let app = reliaburger::meat::AppId::new("web", "default");
    let scaled_by = tokio::time::Instant::now() + Duration::from_secs(60);
    while tokio::time::Instant::now() < scaled_by && live_web_instances(&nodes).await != 3 {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        live_web_instances(&nodes).await,
        3,
        "the cluster didn't converge on the scaled count"
    );

    // A stale precondition is refused and changes nothing.
    let stale = tokio::time::timeout(
        Duration::from_secs(30),
        follower.client.scale("web", "default", 5, Some(1), false),
    )
    .await
    .expect("scale did not hang");
    assert!(stale.is_err(), "a stale current count must be refused");

    // The file's count comes back with the next apply.
    tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config))
        .await
        .expect("apply did not hang")
        .expect("apply succeeded");
    let back_by = tokio::time::Instant::now() + Duration::from_secs(60);
    while tokio::time::Instant::now() < back_by && live_web_instances(&nodes).await != 1 {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        live_web_instances(&nodes).await,
        1,
        "apply didn't put back the file's count"
    );
    for n in &nodes {
        if let Some(council) = &n.handle.council {
            let ds = council.desired_state().await;
            assert_eq!(
                ds.apps[&app].replicas,
                reliaburger::config::Replicas::Fixed(1),
                "node {}",
                n.name
            );
        }
    }

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Every live `web` replica on `nodes`, as `node/instance` with its pid.
async fn live_web_pids(nodes: &[&Node]) -> std::collections::BTreeMap<String, Option<u32>> {
    let mut found = std::collections::BTreeMap::new();
    for node in nodes {
        let Ok(statuses) = node.client.status().await else {
            continue;
        };
        found.extend(
            statuses
                .iter()
                .filter(|s| {
                    s.app_name == "web"
                        && !matches!(s.state.as_str(), "stopped" | "stopping" | "failed")
                })
                .map(|s| (format!("{}/{}", node.name, s.id), s.pid)),
        );
    }
    found
}

/// `relish scale` starts or stops only the difference: the replicas
/// that were running keep their instance ids and their pids when the count
/// goes up, and the ones that stay keep them when it comes down. The app's
/// file names no namespace, which is what made a scale look like a new
/// version: the leader ran a cluster rollout (#1776) and every node rolled
/// the replicas it already ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_scale_leaves_the_running_replicas_alone() {
    let shutdown = CancellationToken::new();

    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("keep1", base, vec![], &shutdown).await;
    let n2 = start_node("keep2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("keep3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];

    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let config = reliaburger::config::Config::parse(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 3
    "#,
    )
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let mut last_apply: Option<tokio::time::Instant> = None;
    while tokio::time::Instant::now() < deadline && live_web_instances(&nodes).await < 3 {
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let _ = tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // What follows is a scale of a version that rolled out everywhere.
    wait_for_released_web(&n1, 1).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let rollouts_before = web_rollouts(&n1).await.expect("web's rollout record");
    assert_eq!(rollouts_before.active, None, "a rollout is still in flight");
    let original = live_web_pids(&nodes).await;
    assert_eq!(original.len(), 3, "app never came up: {original:?}");
    assert!(
        original.values().all(Option::is_some),
        "a running replica has a pid: {original:?}"
    );

    // Long enough for a node-by-node roll to reach every node, were one
    // to start: the leader's reconcile tick, then each node's replacement.
    let settle = Duration::from_secs(20);
    for (replicas, current) in [(5, 3), (2, 5)] {
        tokio::time::timeout(
            Duration::from_secs(30),
            n1.client
                .scale("web", "default", replicas, Some(current), false),
        )
        .await
        .expect("scale did not hang")
        .expect("scale succeeded");
        let scaled_by = tokio::time::Instant::now() + Duration::from_secs(60);
        while tokio::time::Instant::now() < scaled_by
            && live_web_instances(&nodes).await != replicas as usize
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        tokio::time::sleep(settle).await;
        let now = live_web_pids(&nodes).await;
        assert_eq!(
            now.len(),
            replicas as usize,
            "the cluster didn't converge on {replicas}: {now:?}"
        );
        let kept: Vec<_> = original
            .iter()
            .filter(|(id, pid)| now.get(*id) == Some(*pid))
            .collect();
        // Going up keeps all three; coming down to two keeps two of them.
        assert_eq!(
            kept.len(),
            original.len().min(replicas as usize),
            "a scale to {replicas} restarted running replicas: before {original:?}, now {now:?}"
        );
        assert!(
            now.keys().all(|id| !id.contains("-g")),
            "a scale to {replicas} started a new generation: {now:?}"
        );
        // The leader starts no cluster rollout for it either (#1776): the
        // record holds the one released version and the same history.
        let rollouts = web_rollouts(&n1).await.expect("web's rollout record");
        assert_eq!(
            (&rollouts.active, &rollouts.history, rollouts.released.len()),
            (&None, &rollouts_before.history, 1),
            "a scale to {replicas} ran as a rollout"
        );
    }

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Every instance of `apps` on `nodes`, as `node/id:state`, or why a node
/// didn't answer.
async fn app_instances(nodes: &[&Node], apps: &[&str]) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    for node in nodes {
        let statuses = node
            .client
            .status()
            .await
            .map_err(|error| format!("{}: {error}", node.name))?;
        found.extend(
            statuses
                .iter()
                .filter(|s| apps.contains(&s.app_name.as_str()))
                .map(|s| format!("{}/{}:{}", node.name, s.id, s.state)),
        );
    }
    found.sort();
    Ok(found)
}

/// #1500: deleting two services and re-applying them straight away, before
/// the deleted incarnation has retired, converges every cycle: each app is
/// back at its replica count, every instance running, every node resolves
/// the full set of backends, and nothing of the deleted incarnation is left
/// stopped or stopping. The evaluation's fourth cycle wedged until Bun
/// restarted.
///
/// This guards the lifecycle only. Process nodes have no discovery journal,
/// so the wedge itself can't happen here: its reproduction is the agent test
/// `a_reapplied_app_under_a_new_vip_converges_without_a_restart`.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn deleted_apps_reapplied_at_once_converge_every_cycle() {
    const CYCLES: usize = 6;
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("reapply1", base, vec![], &shutdown).await;
    let n2 = start_node("reapply2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("reapply3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Host apps, so each needs a port of its own: two can't share one on a
    // node (#2601).
    let backend_port = cluster_support::listening_port();
    let frontend_port = cluster_support::listening_port();
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.backend]
        script = "exec sleep 600"
        replicas = 2
        port = {backend_port}

        [app.frontend]
        script = "exec sleep 600"
        replicas = 3
        port = {frontend_port}
        [app.frontend.ingress]
        host = "fixture.reapply.test"
    "#,
    ))
    .unwrap();
    assert_listening_on_app_ports(&config);
    let apps = [("backend", 2), ("frontend", 3)];
    let names = ["backend", "frontend"];
    let converged = async |cycle: usize| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            let mut why = None;
            match app_instances(&nodes, &names).await {
                Ok(instances) => {
                    for (app, replicas) in apps {
                        let mine: Vec<_> = instances
                            .iter()
                            .filter(|i| i.contains(&format!("/default__{app}-")))
                            .collect();
                        if mine.len() != replicas || mine.iter().any(|i| !i.ends_with(":ready")) {
                            why = Some(format!("{instances:?}"));
                        }
                    }
                }
                Err(error) => why = Some(error),
            }
            if why.is_none() {
                for node in nodes {
                    for (app, replicas) in apps {
                        let healthy = node
                            .client
                            .resolve(app)
                            .await
                            .map(|r| r.healthy_backends)
                            .unwrap_or(0);
                        if healthy != replicas {
                            why = Some(format!(
                                "{} resolves {app} to {healthy} healthy backends",
                                node.name
                            ));
                        }
                    }
                }
            }
            let Some(why) = why else {
                return;
            };
            assert!(
                tokio::time::Instant::now() < deadline,
                "cycle {cycle} never converged: {why}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };

    tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config))
        .await
        .expect("apply did not hang")
        .expect("apply succeeded");
    converged(0).await;
    for cycle in 1..=CYCLES {
        for app in names {
            tokio::time::timeout(Duration::from_secs(15), n1.client.delete(app, "default"))
                .await
                .expect("delete did not hang")
                .expect("delete succeeded");
        }
        // Straight back, while the deleted incarnation is still retiring.
        tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config))
            .await
            .expect("apply did not hang")
            .expect("apply succeeded");
        converged(cycle).await;
    }

    shutdown.cancel();
    for n in nodes {
        if let Some(council) = &n.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// The nodes with a live instance of `app`.
async fn nodes_with_live(nodes: &[&Node], app: &str) -> Vec<String> {
    let mut found = Vec::new();
    for node in nodes {
        if let Ok(statuses) = node.client.status().await
            && statuses.iter().any(|s| {
                s.app_name == app && !matches!(s.state.as_str(), "stopped" | "stopping" | "failed")
            })
        {
            found.push(node.name.clone());
        }
    }
    found
}

/// Apply `toml` through `node` until `app` is live, and say where.
async fn apply_until_live(node: &Node, nodes: &[&Node], toml: &str, app: &str) -> Vec<String> {
    let config = reliaburger::config::Config::parse(toml).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let mut last_apply: Option<tokio::time::Instant> = None;
    while tokio::time::Instant::now() < deadline {
        let live = nodes_with_live(nodes, app).await;
        if !live.is_empty() {
            return live;
        }
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let _ = tokio::time::timeout(Duration::from_secs(15), node.client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{app} never came up");
}

/// Stop `app` and wait until no node runs a live instance of it.
async fn stop_until_gone(node: &Node, nodes: &[&Node], app: &str) {
    tokio::time::timeout(Duration::from_secs(15), node.client.stop(app, "default"))
        .await
        .expect("stop did not hang")
        .expect("stop succeeded");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        if nodes_with_live(nodes, app).await.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{app} was not torn down after stop");
}

/// #914: an app that names an image needs a container runtime, and a node
/// on `--runtime process` refuses one. With one such node and two that run
/// containers, the image app never lands on the process node. Pinned to the
/// process node's zone, it's unschedulable, with that reason, instead of
/// placed where it would be refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn an_image_app_is_never_placed_on_a_process_only_node() {
    let shutdown = CancellationToken::new();

    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let process_setup = NodeSetup {
        labels: [("zone".to_string(), "a".to_string())].into(),
        process_only: true,
        ..NodeSetup::default()
    };
    let n1 = start_node_with("p1", base, vec![], &shutdown, None, process_setup).await;
    let n2 = start_labelled_node(
        "c2",
        base + 4,
        vec![local(base)],
        &shutdown,
        &[("zone", "b")],
    )
    .await;
    let n3 = start_labelled_node(
        "c3",
        base + 8,
        vec![local(base)],
        &shutdown,
        &[("zone", "b")],
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let image = r#"
        [app.web]
        image = "app:v1"
        command = ["sleep", "600"]
        replicas = 2
    "#;
    apply_until_live(&n1, &nodes, image, "web").await;
    let placed = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let mut live = nodes_with_live(&nodes, "web").await;
            live.sort();
            if live.len() == 2 {
                return live;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("web never ran two replicas");
    assert_eq!(placed, ["c2", "c3"]);
    let on_process_node = n1.client.status().await.unwrap();
    assert!(
        on_process_node.iter().all(|row| row.app_name != "web"),
        "the process node was handed an image app: {on_process_node:?}"
    );

    let pinned = reliaburger::config::Config::parse(
        r#"
        [app.pinned]
        image = "app:v1"
        command = ["sleep", "600"]

        [app.pinned.placement]
        required = ["zone=a"]
    "#,
    )
    .unwrap();
    let app = reliaburger::meat::AppId::new("pinned", "default");
    let reason = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let _ = tokio::time::timeout(Duration::from_secs(15), n2.client.apply(&pinned)).await;
            for node in nodes {
                let Some(council) = node.handle.council.as_ref() else {
                    continue;
                };
                if let Some(short) = council.desired_state().await.unschedulable.get(&app) {
                    return short.reason;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("the pinned image app was never reported unschedulable");
    assert_eq!(
        reason,
        reliaburger::meat::types::UnplacedReason::NoContainerRuntime
    );
    assert!(nodes_with_live(&nodes, "pinned").await.is_empty());

    shutdown.cancel();
}

/// The shortfall the council records for `app`, read from whichever node
/// has the council's state.
async fn recorded_shortfall(
    nodes: &[&Node],
    app: &reliaburger::meat::AppId,
) -> Option<reliaburger::meat::types::Unschedulable> {
    for node in nodes {
        let Some(council) = node.handle.council.as_ref() else {
            continue;
        };
        if let Some(short) = council.desired_state().await.unschedulable.get(app) {
            return Some(*short);
        }
    }
    None
}

/// Apply `config` through `entry` until the council records `expected` as
/// `app`'s shortfall. A node that hasn't reported ready yet can make the
/// first pass record another reason, so only the expected one ends the wait.
async fn apply_until_short(
    entry: &Node,
    nodes: &[&Node],
    config: &reliaburger::config::Config,
    app: &reliaburger::meat::AppId,
    expected: reliaburger::meat::types::Unschedulable,
) {
    let mut seen = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while tokio::time::Instant::now() < deadline {
        let _ = tokio::time::timeout(Duration::from_secs(15), entry.client.apply(config)).await;
        let settle = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < settle {
            seen = recorded_shortfall(nodes, app).await;
            if seen == Some(expected) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    panic!("{app} never recorded {expected:?} as its shortfall; last seen {seen:?}");
}

/// Every `app` instance any node lists, live or not, as
/// `(node, id, state, pid, restarts)`.
async fn every_instance_of(
    nodes: &[&Node],
    app: &str,
) -> Vec<(String, String, String, Option<u32>, u32)> {
    let mut found = Vec::new();
    for node in nodes {
        for status in node.client.status().await.unwrap_or_default() {
            if status.app_name == app {
                found.push((
                    node.name.clone(),
                    status.id,
                    status.state,
                    status.pid,
                    status.restart_count,
                ));
            }
        }
    }
    found.sort();
    found
}

/// `GET /` on `127.0.0.1:port`, returning the status line.
async fn status_line(port: u16) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let ask = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        stream
            .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .await
            .ok()?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.ok()?;
        let response = String::from_utf8_lossy(&response);
        response.lines().next().map(str::to_string)
    };
    tokio::time::timeout(Duration::from_secs(5), ask)
        .await
        .ok()
        .flatten()
}

/// #2611: a host app listens on the node's own port, so a node holds one
/// instance of one host app per port. `testapp`, a real HTTP server, runs as
/// a host app pinned by label to the one `edge` node, with two replicas. One
/// runs; the other waits with `host_port_taken`. A second app on the same
/// port, pinned to the same node, waits the same way. Throughout, the one
/// listener keeps answering on the port, and no second instance is ever
/// started there to fail its bind. Before the fix the leader put both
/// replicas on the edge node, and the second `testapp` failed to bind and
/// restarted in a loop; the rival app was refused by the node, pass after
/// pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_host_apps_port_holds_one_instance_per_node() {
    use reliaburger::meat::types::{UnplacedReason, Unschedulable};

    let shutdown = CancellationToken::new();
    // Three nodes' ports, and one more for the app to listen on.
    let ports = reserve_port_block_lease(3 * PORTS_PER_NODE + 1);
    let base = ports.base;
    let app_port = base + 3 * PORTS_PER_NODE;
    let n1 = start_labelled_node("h1", base, vec![], &shutdown, &[("role", "edge")]).await;
    let n2 = start_labelled_node(
        "h2",
        base + 4,
        vec![local(base)],
        &shutdown,
        &[("role", "core")],
    )
    .await;
    let n3 = start_labelled_node(
        "h3",
        base + 8,
        vec![local(base)],
        &shutdown,
        &[("role", "core")],
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let host_app = |name: &str, replicas: u32| {
        reliaburger::config::Config::parse(&format!(
            r#"
            [app.{name}]
            script = "exec {testapp} --mode healthy --port {app_port}"
            port = {app_port}
            replicas = {replicas}

            [app.{name}.placement]
            required = ["role=edge"]
            "#,
            testapp = env!("CARGO_BIN_EXE_testapp"),
        ))
        .unwrap()
    };

    let edge = reliaburger::meat::AppId::new("edge", "default");
    let short = Unschedulable {
        placed: 1,
        wanted: 2,
        reason: UnplacedReason::HostPortTaken,
    };
    apply_until_short(&n2, &nodes, &host_app("edge", 2), &edge, short).await;
    assert_eq!(
        short.to_string(),
        "placed 1 of 2 replicas: every node that could run it already has its port taken"
    );

    // The one replica comes up on the edge node and answers on the port.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let serving = loop {
        let instances = every_instance_of(&nodes, "edge").await;
        if let [(node, id, state, Some(pid), _)] = instances.as_slice()
            && state == "ready"
            && status_line(app_port).await.as_deref() == Some("HTTP/1.1 200 OK")
        {
            assert_eq!(node, "h1");
            break (id.clone(), *pid);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "edge never ran one replica serving on {app_port}: {instances:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };

    let rival = reliaburger::meat::AppId::new("rival", "default");
    let short = Unschedulable {
        placed: 0,
        wanted: 1,
        reason: UnplacedReason::HostPortTaken,
    };
    apply_until_short(&n2, &nodes, &host_app("rival", 1), &rival, short).await;

    // Hold still: the same process serves, nothing else is started beside
    // it, and nothing restarts.
    let until = tokio::time::Instant::now() + Duration::from_secs(12);
    while tokio::time::Instant::now() < until {
        let instances = every_instance_of(&nodes, "edge").await;
        assert_eq!(
            instances,
            [(
                "h1".to_string(),
                serving.0.clone(),
                "ready".to_string(),
                Some(serving.1),
                0
            )],
            "a second edge instance started, or the first restarted"
        );
        let rivals = every_instance_of(&nodes, "rival").await;
        assert!(rivals.is_empty(), "rival was started: {rivals:?}");
        assert_eq!(
            status_line(app_port).await.as_deref(),
            Some("HTTP/1.1 200 OK")
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        recorded_shortfall(&nodes, &edge)
            .await
            .map(|short| short.reason),
        Some(UnplacedReason::HostPortTaken)
    );

    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// V02 soak on 9e6a6b6: `relish stop` then `apply` brought a volume app back
/// on another node, with an empty volume. It must go back to the node that
/// holds its data, even when the scheduler would now rather go elsewhere.
/// #657: a cold move takes a replica with no volume from its node to
/// another. It stops on the source before it starts on the target, keeps
/// its ordinal (and so its instance name), and the move ends completed.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_cold_move_carries_a_replica_to_another_node() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("m1", base, vec![], &shutdown).await;
    let n2 = start_node("m2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("m3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let web = r#"
        [app.web]
        image = "app:v1"
        command = ["sleep", "600"]
    "#;
    let source = apply_until_live(&n1, &nodes, web, "web").await;
    assert_eq!(source.len(), 1, "{source:?}");
    let target = ["m1", "m2", "m3"]
        .into_iter()
        .find(|name| *name != source[0])
        .unwrap()
        .to_string();

    let command = reliaburger::moves::MoveCommand {
        app: "web".into(),
        namespace: "default".into(),
        replica: None,
        to: target.clone(),
        mode: reliaburger::moves::MoveMode::Cold,
    };
    let record = n1
        .client
        .move_request(&command)
        .await
        .expect("move accepted");
    assert_eq!(record.replica.ordinal, 0);

    // Never on two nodes at once, and on the target in the end.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut done = false;
    while tokio::time::Instant::now() < deadline {
        let live = nodes_with_live(&nodes, "web").await;
        assert!(live.len() <= 1, "web runs on {live:?} at once");
        let listing = n1.client.moves().await.expect("move listing");
        let phase = listing
            .moves
            .iter()
            .find(|m| m.id == record.id)
            .map(|m| m.phase);
        if phase == Some(reliaburger::moves::MovePhase::Completed) && live == [target.clone()] {
            done = true;
            break;
        }
        assert_ne!(phase, Some(reliaburger::moves::MovePhase::Cancelled));
        assert_ne!(phase, Some(reliaburger::moves::MovePhase::RecoveryRequired));
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(done, "the move never completed on {target}");

    let on_target = nodes.iter().find(|n| n.name == target).unwrap();
    let statuses = on_target.client.status().await.unwrap();
    assert!(
        statuses.iter().any(|s| s.id == "default__web-0"),
        "the replica keeps its ordinal: {:?}",
        statuses.iter().map(|s| &s.id).collect::<Vec<_>>()
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Where `node` keeps `app`'s managed volume at `/data`.
fn volume_on(node: &str, app: &str) -> std::path::PathBuf {
    data_root()
        .join(node)
        .join("volumes/default")
        .join(app)
        .join("data")
}

/// Write `contents` to `path` and make it durable, as an app acknowledging
/// a write would: the file and its directory are synced.
fn acknowledged_write(path: &std::path::Path, contents: &[u8]) {
    use std::io::Write;
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(contents).unwrap();
    file.sync_all().unwrap();
    std::fs::File::open(path.parent().unwrap())
        .unwrap()
        .sync_all()
        .unwrap();
}

/// Move `app`'s replica to `target` through `via` and wait until the move
/// completed with the replica live on `target` alone; it never runs on two
/// nodes at once on the way.
async fn move_until_completed(via: &Node, nodes: &[&Node], app: &str, target: &str) {
    let command = reliaburger::moves::MoveCommand {
        app: app.into(),
        namespace: "default".into(),
        replica: None,
        to: target.to_string(),
        mode: reliaburger::moves::MoveMode::Cold,
    };
    let record = via
        .client
        .move_request(&command)
        .await
        .expect("move accepted");
    assert!(record.carries_volumes, "{record:?}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while tokio::time::Instant::now() < deadline {
        let live = nodes_with_live(nodes, app).await;
        assert!(live.len() <= 1, "{app} runs on {live:?} at once");
        let listing = via.client.moves().await.expect("move listing");
        let moved = listing.moves.iter().find(|m| m.id == record.id);
        let phase = moved.map(|m| m.phase);
        if phase == Some(reliaburger::moves::MovePhase::Completed) && live == [target.to_string()] {
            return;
        }
        assert!(
            !matches!(
                phase,
                Some(
                    reliaburger::moves::MovePhase::Cancelled
                        | reliaburger::moves::MovePhase::RecoveryRequired
                        | reliaburger::moves::MovePhase::Released
                )
            ),
            "the move failed: {moved:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the move of {app} to {target} never completed");
}

/// #657 step 4: a cold move of a volume app carries every acknowledged
/// write to the target, through the real reconcilers, leader loop and the
/// source's API: the target's volume holds the data, and the source keeps
/// its old copy as a tombstone.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_cold_move_carries_a_volume_and_its_data_to_another_node() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("d1", base, vec![], &shutdown).await;
    let n2 = start_node("d2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("d3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let db = r#"
        [app.db]
        image = "db:v1"
        command = ["sleep", "600"]
        [[app.db.volumes]]
        path = "/data"
    "#;
    let source = apply_until_live(&n1, &nodes, db, "db").await;
    assert_eq!(source.len(), 1, "{source:?}");
    let source = source[0].clone();
    let volume = volume_on(&source, "db");
    let provisioned = wait_until(Duration::from_secs(15), || volume.is_dir()).await;
    assert!(provisioned, "{} was never provisioned", volume.display());
    std::fs::create_dir_all(volume.join("journal")).unwrap();
    acknowledged_write(&volume.join("journal/000001"), b"write 1\n");
    acknowledged_write(&volume.join("journal/000002"), b"write 2\n");

    let target = ["d1", "d2", "d3"]
        .into_iter()
        .find(|name| *name != source)
        .unwrap();
    move_until_completed(&n1, &nodes, "db", target).await;

    let moved = volume_on(target, "db");
    assert_eq!(
        std::fs::read(moved.join("journal/000001")).unwrap(),
        b"write 1\n"
    );
    assert_eq!(
        std::fs::read(moved.join("journal/000002")).unwrap(),
        b"write 2\n"
    );
    let tombstones: Vec<_> = std::fs::read_dir(volume.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("data.move-tombstone-") && !name.ends_with(".json"))
        .collect();
    assert_eq!(
        tombstones.len(),
        1,
        "the source keeps its old copy: {tombstones:?}"
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Export one snapshot of `default/db`'s `/data` holding `files`, as
/// `node` would with `seal`, into the `file://` store at `store`; its
/// manifest key. The snapshot is a plain directory the export reads as it
/// would a Btrfs one, so this runs on any filesystem.
async fn export_archive(
    store: &std::path::Path,
    node: &str,
    seal: &std::sync::Arc<reliaburger::grill::archive::ArchiveSeal>,
    files: &[(&str, &[u8])],
) -> String {
    export_archive_of(store, node, seal, "/data", 1000, files).await
}

/// [`export_archive`] for any volume path, taken at `secs`.
async fn export_archive_of(
    store: &std::path::Path,
    node: &str,
    seal: &std::sync::Arc<reliaburger::grill::archive::ArchiveSeal>,
    volume_path: &str,
    secs: u64,
    files: &[(&str, &[u8])],
) -> String {
    let source = tempfile::tempdir().unwrap();
    let meta = reliaburger::grill::snapshot::SnapshotMeta {
        schema: reliaburger::grill::snapshot::SNAPSHOT_META_SCHEMA,
        namespace: "default".into(),
        app: "db".into(),
        volume_path: volume_path.into(),
        name: secs.to_string(),
        created_at: std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
        size_bytes: 0,
        exports: Vec::new(),
    };
    let snapshots = reliaburger::grill::snapshot::SnapshotManager::new(source.path());
    let dir = snapshots.snapshot_path(&meta);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    snapshots.write_meta(&dir, &meta).unwrap();
    let uploader = reliaburger::bun::snapshot_worker::SnapshotUploader::from_url(
        &format!("file://{}", store.display()),
        node,
        Duration::from_secs(60),
        seal.clone(),
    )
    .unwrap();
    let report = reliaburger::bun::snapshot_worker::snapshot_tick(
        source.path(),
        7,
        Some(&uploader),
        std::time::SystemTime::UNIX_EPOCH,
        &reliaburger::bun::snapshot_scope::SettledScope::Everything,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(report.uploaded, 1, "{:?}", report.errors);
    snapshots.list("default", "db").unwrap()[0].exports[0]
        .manifest
        .clone()
}

/// #2115 (0.4.2 group 2): restore a volume app from a `file://` store onto
/// the other node of two. The restore refuses while the app runs on its
/// live home; once it's stopped, the target unpacks the archive into the
/// move's staging, activation switches it in and makes the target the
/// app's home, the app stays stopped until it's applied again and then
/// starts there on the archive's data, and the old home keeps its copy as
/// a tombstone. #3350: the store also holds a newer archive of a tombstone
/// (as an older build's schedule uploaded after a failover), and the
/// restore, with no `--archive`, picks the archive of the volume the app
/// declares, through `relish`'s own path. #3367: a second restore, with
/// a newer archive the old home took after it had handed the app on in
/// the store, takes the new home's, even asked through the node that has no
/// council seat.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_restore_puts_an_archive_back_on_the_other_node_of_two() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let setup = || NodeSetup {
        council_size_cap: Some(1),
        ..NodeSetup::default()
    };
    let n1 = start_node_with("r1", base, vec![], &shutdown, None, setup()).await;
    let n2 = start_node_with("r2", base + 4, vec![local(base)], &shutdown, None, setup()).await;
    let nodes = [&n1, &n2];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let seal = std::sync::Arc::new(reliaburger::grill::archive::ArchiveSeal::new(
        [5; 32],
        "sha256:restore-cluster-test".into(),
    ));
    for node in ["r1", "r2"] {
        reliaburger::moves::restore::set_archive_seal(node, Some(seal.clone()));
    }

    let db = r#"
        [app.db]
        image = "db:v1"
        command = ["sleep", "600"]
        [[app.db.volumes]]
        path = "/data"
    "#;
    let home = apply_until_live(&n1, &nodes, db, "db").await[0].clone();
    let volume = volume_on(&home, "db");
    let provisioned = wait_until(Duration::from_secs(15), || volume.is_dir()).await;
    assert!(provisioned, "{} was never provisioned", volume.display());
    acknowledged_write(&volume.join("rows"), b"written after the backup\n");
    let store = tempfile::tempdir().unwrap();
    let manifest = export_archive(
        store.path(),
        &home,
        &seal,
        &[("rows", b"from the archive\n")],
    )
    .await;
    let target = if home == "r1" { "r2" } else { "r1" };
    export_archive_of(
        store.path(),
        target,
        &seal,
        "/data.move-tombstone-m1-e0",
        2000,
        &[("rows", b"the tombstone\n")],
    )
    .await;
    let from = format!("file://{}", store.path().display());
    let request = reliaburger::relish::commands::RestoreFromStore {
        app: "db",
        namespace: "default",
        from: &from,
        archives: &[],
        to: Some(target),
        node_is_off: None,
    };
    let refused = reliaburger::relish::commands::restore_from_store(&n1.client, &request).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("stop it first")),
        "{refused:?}"
    );

    tokio::time::timeout(Duration::from_secs(15), n1.client.stop("db", "default"))
        .await
        .expect("stop did not hang")
        .expect("stop succeeded");
    let mut stopped = false;
    for _ in 0..120 {
        if nodes_with_live(&nodes, "db").await.is_empty() {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(stopped, "db never stopped");
    let record = reliaburger::relish::commands::restore_from_store(&n1.client, &request)
        .await
        .expect("restore accepted");
    assert!(record.is_restore(), "{record:?}");
    let restored: Vec<_> = record
        .restore
        .iter()
        .flat_map(|source| &source.archives)
        .map(|archive| (archive.volume.as_str(), archive.manifest.as_str()))
        .collect();
    assert_eq!(restored, [("/data", manifest.as_str())]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let live = nodes_with_live(&nodes, "db").await;
        assert!(live.len() <= 1, "db runs on {live:?} at once");
        let listing = n1.client.moves().await.expect("move listing");
        let restored = listing.moves.iter().find(|m| m.id == record.id).cloned();
        let phase = restored.as_ref().map(|m| m.phase);
        assert!(
            live.is_empty(),
            "the stopped app started during its restore: {live:?}"
        );
        if phase == Some(reliaburger::moves::MovePhase::Completed) {
            break;
        }
        assert!(
            !matches!(
                phase,
                Some(
                    reliaburger::moves::MovePhase::Cancelled
                        | reliaburger::moves::MovePhase::RecoveryRequired
                        | reliaburger::moves::MovePhase::Released
                )
            ),
            "the restore failed: {restored:?}"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "the restore never completed: {restored:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        std::fs::read(volume_on(target, "db").join("rows")).unwrap(),
        b"from the archive\n"
    );
    let tombstones: Vec<_> = std::fs::read_dir(volume.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("data.move-tombstone-") && !name.ends_with(".json"))
        .collect();
    assert_eq!(
        tombstones.len(),
        1,
        "the old home keeps its copy: {tombstones:?}"
    );
    // The app stays stopped after its restore (#3265 review); applying it
    // again starts it on its new home, on the archive's data.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        nodes_with_live(&nodes, "db").await.is_empty(),
        "still stopped"
    );
    let started = apply_until_live(&n1, &nodes, db, "db").await;
    assert_eq!(started, [target.to_string()]);
    assert_eq!(
        std::fs::read(volume_on(target, "db").join("rows")).unwrap(),
        b"from the archive\n"
    );

    // #3367: the old home, cut off, kept snapshotting after the restore
    // handed the app on, and uploaded an archive once its link was back:
    // newer than the new home's, and stale. A restore with no `--archive`
    // takes the new home's.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    export_archive_of(
        store.path(),
        &home,
        &seal,
        "/data",
        now + 600,
        &[("rows", b"the old home's stale copy\n")],
    )
    .await;
    let current = export_archive_of(
        store.path(),
        target,
        &seal,
        "/data",
        now + 60,
        &[("rows", b"the new home's\n")],
    )
    .await;
    tokio::time::timeout(Duration::from_secs(15), n1.client.stop("db", "default"))
        .await
        .expect("stop did not hang")
        .expect("stop succeeded");
    let mut stopped = false;
    for _ in 0..120 {
        if nodes_with_live(&nodes, "db").await.is_empty() {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(stopped, "db never stopped again");
    let back = reliaburger::relish::commands::RestoreFromStore {
        to: Some(home.as_str()),
        ..request
    };
    // Asked through the node with no council seat, which knows of no move
    // itself (#3367 review).
    let seatless = nodes
        .iter()
        .find(|node| !*node.thinks_leader.borrow())
        .expect("one of the two has no seat");
    let record = reliaburger::relish::commands::restore_from_store(&seatless.client, &back)
        .await
        .expect("second restore accepted");
    let restored: Vec<_> = record
        .restore
        .iter()
        .flat_map(|source| &source.archives)
        .map(|archive| archive.manifest.as_str())
        .collect();
    assert_eq!(restored, [current.as_str()], "{record:?}");

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Every file under a `rbtest-*` copy of `db`'s `/data` on any node, with
/// its contents.
fn scratch_copies(nodes: &[&str]) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for node in nodes {
        let Ok(namespaces) = std::fs::read_dir(data_root().join(node).join("volumes")) else {
            continue;
        };
        for namespace in namespaces.flatten() {
            if !namespace
                .file_name()
                .to_string_lossy()
                .starts_with("rbtest-")
            {
                continue;
            }
            let rows = namespace.path().join("db/data/rows");
            if let Ok(bytes) = std::fs::read(&rows) {
                found.push((rows, bytes));
            }
        }
    }
    found
}

/// #632 (0.4.2 group 5): rehearse a volume app's recovery from a `file://`
/// store on two nodes. The rehearsal restores the archive into a scratch
/// copy in a test lease's namespace, which starts on the archive's data
/// while the app keeps running on its own; the lease's cleanup removes the
/// copy and the report says it's gone. The production volume's bytes, its
/// snapshots and its instance never change. A rehearsal under another
/// master key fails as `wrong_key`, and `relish inspect`'s evidence shows
/// the last rehearsal.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_rehearsal_restores_an_archive_into_a_scratch_copy_and_removes_it() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let auth = NodeFaultAuth::admin("rehearsal-test");
    let n1 = start_node_with_auth("h1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth("h2", base + 4, vec![local(base)], &shutdown, Some(auth)).await;
    let nodes = [&n1, &n2];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let seal = std::sync::Arc::new(reliaburger::grill::archive::ArchiveSeal::new(
        [5; 32],
        "sha256:rehearsal-cluster-test".into(),
    ));
    for node in ["h1", "h2"] {
        reliaburger::moves::restore::set_archive_seal(node, Some(seal.clone()));
    }

    let db = r#"
        [app.db]
        image = "db:v1"
        command = ["sleep", "600"]
        [[app.db.volumes]]
        path = "/data"
    "#;
    let home = apply_until_live(&n1, &nodes, db, "db").await[0].clone();
    let volume = volume_on(&home, "db");
    let provisioned = wait_until(Duration::from_secs(15), || volume.is_dir()).await;
    assert!(provisioned, "{} was never provisioned", volume.display());
    acknowledged_write(&volume.join("rows"), b"written after the backup\n");
    let store = tempfile::tempdir().unwrap();
    let manifest = export_archive(
        store.path(),
        &home,
        &seal,
        &[("rows", b"from the archive\n")],
    )
    .await;
    let production_before = (
        std::fs::read(volume.join("rows")).unwrap(),
        n1.client.snapshot_list("db", "default").await.ok(),
        n1.client
            .cluster_status()
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.instance.namespace == "default" && row.instance.app_name == "db")
            .map(|row| (row.node, row.instance.id))
            .collect::<Vec<_>>(),
    );

    // Watch for the copy's data while the rehearsal runs: it lives under
    // the lease's namespace, never under `default`.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let watching = CancellationToken::new();
    let watcher = {
        let seen = seen.clone();
        let watching = watching.clone();
        tokio::spawn(async move {
            while !watching.is_cancelled() {
                let found = scratch_copies(&["h1", "h2"]);
                if !found.is_empty() {
                    seen.lock().unwrap().extend(found);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };
    let options = reliaburger::relish::rehearse::RehearseOptions {
        app: "db".into(),
        namespace: "default".into(),
        from: format!("file://{}", store.path().display()),
        archives: Vec::new(),
        validate: None,
        // No eBPF on the wired harness, so no node could enforce a denied
        // egress; the unit tests cover the copy's denied allowlist.
        allow_egress: true,
        timeout: Duration::from_secs(90),
    };
    let record = tokio::time::timeout(
        Duration::from_secs(180),
        reliaburger::relish::rehearse::rehearse(&n1.client, &options),
    )
    .await
    .expect("the rehearsal finished")
    .expect("the rehearsal ran");
    watching.cancel();
    watcher.await.unwrap();
    assert_eq!(
        record.outcome,
        reliaburger::rehearsal::Outcome::Passed,
        "{record:#?}"
    );
    assert_eq!(record.cleanup, reliaburger::rehearsal::Cleanup::Confirmed);
    assert!(record.timings.restore_ms.is_some() && record.timings.start_ms.is_some());
    assert_eq!(record.archives[0].manifest, manifest);
    assert_eq!(record.archives[0].taken_at_unix_ms, 1_000_000);
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(path, bytes)| bytes == b"from the archive\n"
                && path.to_string_lossy().contains(&record.scratch_namespace)),
        "the copy never ran on the archive's data: {seen:?}"
    );
    assert!(
        scratch_copies(&["h1", "h2"]).is_empty(),
        "the copy's volume outlived its lease"
    );
    let production_after = (
        std::fs::read(volume.join("rows")).unwrap(),
        n1.client.snapshot_list("db", "default").await.ok(),
        n1.client
            .cluster_status()
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.instance.namespace == "default" && row.instance.app_name == "db")
            .map(|row| (row.node, row.instance.id))
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        production_before, production_after,
        "the rehearsal touched production"
    );
    let evidence = n1.client.desired_apps().await.unwrap();
    let last = evidence
        .iter()
        .find(|app| app.namespace == "default" && app.app == "db")
        .and_then(|app| app.last_rehearsal.clone())
        .expect("inspect's evidence names the rehearsal");
    assert_eq!(last.id, record.id);
    assert_eq!(last.outcome, reliaburger::rehearsal::LastOutcome::Passed);

    // An archive the cluster can't open fails by the reader's code, and
    // its copy is still removed.
    let other_key = std::sync::Arc::new(reliaburger::grill::archive::ArchiveSeal::new(
        [6; 32],
        "sha256:rehearsal-cluster-test".into(),
    ));
    for node in ["h1", "h2"] {
        reliaburger::moves::restore::set_archive_seal(node, Some(other_key.clone()));
    }
    let failed = tokio::time::timeout(
        Duration::from_secs(180),
        reliaburger::relish::rehearse::rehearse(&n1.client, &options),
    )
    .await
    .expect("the rehearsal finished")
    .expect("the rehearsal ran");
    assert!(
        matches!(&failed.outcome, reliaburger::rehearsal::Outcome::Failed { code, .. } if code == "wrong_key"),
        "{failed:#?}"
    );
    assert_eq!(failed.cleanup, reliaburger::rehearsal::Cleanup::Confirmed);
    assert!(scratch_copies(&["h1", "h2"]).is_empty());
    let listed = n1.client.rehearsals().await.unwrap().rehearsals;
    assert_eq!(listed.len(), 2, "{listed:#?}");
    assert_eq!(listed[0].id, failed.id, "newest first");

    // Whatever ran a rehearsal dies after the council started it: nobody
    // finishes it, its short lease expires and is cleaned up, and once the
    // finishing grace has passed it reads as abandoned with its cleanup
    // confirmed.
    let started = n1
        .client
        .rehearsal_start(&reliaburger::rehearsal::RehearsalStart {
            id: "0d1e2a3d0d1e2a3d".into(),
            app: "db".into(),
            namespace: "default".into(),
            from: format!("file://{}", store.path().display()),
            archives: record.archives.clone(),
            validation: reliaburger::rehearsal::Validation::Health,
            allow_egress: true,
            ttl_seconds: 2,
        })
        .await
        .expect("the rehearsal started");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let abandoned = loop {
        let seen = n1.client.rehearsals().await.ok().and_then(|listing| {
            listing
                .rehearsals
                .into_iter()
                .find(|r| r.id == started.record.id)
        });
        if let Some(seen) = seen
            && seen.cleanup == reliaburger::rehearsal::Cleanup::Confirmed
        {
            break seen;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the abandoned rehearsal's lease was never cleaned up"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert!(
        matches!(&abandoned.outcome, reliaburger::rehearsal::Outcome::Failed { code, .. } if code == "abandoned"),
        "{abandoned:#?}"
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Three nodes for #3310's restore tests: `db` pinned to zone b, so on f3,
/// with an archive of its volume in a `file://` store. f1 and f2 have
/// tokens of their own, so a test can restart them.
struct RestoreSetup {
    _ports: PortBlockReservation,
    base: u16,
    root: CancellationToken,
    tokens: [CancellationToken; 3],
    nodes: [Option<Node>; 3],
    /// When the nodes started: their move loops watch gossip from then.
    started: tokio::time::Instant,
    store: tempfile::TempDir,
    manifest: String,
}

/// A #3310 node: placements on a lost node stay put for the whole test, so
/// only the restore takes db off its dead home.
fn restore_node_setup(zone: &str, keep_data_dir: bool) -> NodeSetup {
    NodeSetup {
        labels: [("zone".to_string(), zone.to_string())].into(),
        stale_node_grace: Some(Duration::from_secs(600)),
        keep_data_dir,
        ..NodeSetup::default()
    }
}

const RESTORE_NODES: [(&str, &str); 3] = [("f1", "a"), ("f2", "a"), ("f3", "b")];

async fn start_restore_node(setup: &RestoreSetup, index: usize, keep_data_dir: bool) -> Node {
    let (name, zone) = RESTORE_NODES[index];
    let port = setup.base + 4 * index as u16;
    let seeds = if index == 0 {
        vec![]
    } else {
        vec![local(setup.base)]
    };
    start_node_with(
        name,
        port,
        seeds,
        &setup.tokens[index],
        None,
        restore_node_setup(zone, keep_data_dir),
    )
    .await
}

async fn wait_for_a_leader(nodes: &[&Node]) {
    let ready = wait_until(Duration::from_secs(60), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
}

async fn restore_setup() -> RestoreSetup {
    let root = CancellationToken::new();
    let ports = reserve_port_block_lease(4 * PORTS_PER_NODE);
    let mut setup = RestoreSetup {
        base: ports.base,
        _ports: ports,
        tokens: [root.child_token(), root.child_token(), root.child_token()],
        root,
        nodes: [None, None, None],
        started: tokio::time::Instant::now(),
        store: tempfile::tempdir().unwrap(),
        manifest: String::new(),
    };
    for index in 0..3 {
        setup.nodes[index] = Some(start_restore_node(&setup, index, false).await);
    }
    let live: Vec<&Node> = setup.nodes.iter().flatten().collect();
    wait_for_a_leader(&live).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let seal = std::sync::Arc::new(reliaburger::grill::archive::ArchiveSeal::new(
        [7; 32],
        "sha256:restore-pickup-test".into(),
    ));
    for node in ["f1", "f2", "f3", "f4"] {
        reliaburger::moves::restore::set_archive_seal(node, Some(seal.clone()));
    }
    let db = r#"
        [app.db]
        image = "db:v1"
        command = ["sleep", "600"]
        [app.db.placement]
        required = ["zone=b"]
        [[app.db.volumes]]
        path = "/data"
    "#;
    let home = apply_until_live(live[0], &live, db, "db").await;
    assert_eq!(home, ["f3"], "db is pinned to zone b");
    let volume = volume_on("f3", "db");
    let provisioned = wait_until(Duration::from_secs(45), || volume.is_dir()).await;
    assert!(provisioned, "f3 never provisioned db's volume");
    setup.manifest = export_archive(
        setup.store.path(),
        "f3",
        &seal,
        &[("rows", b"from the archive\n")],
    )
    .await;
    setup
}

/// Stop `index`'s Bun, as a power cut or `systemctl stop` would.
async fn stop_restore_node(setup: &mut RestoreSetup, index: usize) {
    let node = setup.nodes[index].take().unwrap();
    setup.tokens[index].cancel();
    if let Some(council) = &node.handle.council {
        council.shutdown().await.ok();
    }
    drop(node);
}

/// f3, db's home, loses power; when f1's API stopped listing it.
async fn power_off_the_home(setup: &mut RestoreSetup) -> tokio::time::Instant {
    stop_restore_node(setup, 2).await;
    for observer in setup.nodes.iter().flatten() {
        assert!(
            wait_until_api_view_drops(observer, "f3", Duration::from_secs(60)).await,
            "{} still lists f3 as live",
            observer.name
        );
    }
    tokio::time::Instant::now()
}

/// A fresh machine, f4, joins in zone b.
async fn start_the_fresh_target(setup: &RestoreSetup) -> Node {
    let n4 = start_node_with(
        "f4",
        setup.base + 12,
        vec![local(setup.base)],
        &setup.root,
        None,
        restore_node_setup("b", false),
    )
    .await;
    let observer = setup.nodes[0].as_ref().unwrap();
    let joined = wait_until(Duration::from_secs(30), || {
        peer_state(observer, "f4") == Some(reliaburger::mustard::state::NodeState::Alive)
    })
    .await;
    assert!(joined, "f4 never joined");
    n4
}

/// Restore db onto f4 through f1, saying f3 is powered off, and follow it
/// to completion: when it was requested, and when it was first seen
/// prepared.
async fn restore_onto_the_fresh_target(
    setup: &RestoreSetup,
) -> (tokio::time::Instant, tokio::time::Instant) {
    use reliaburger::moves::MovePhase;

    let client = &setup.nodes[0].as_ref().unwrap().client;
    let command = reliaburger::moves::RestoreCommand {
        app: "db".into(),
        namespace: "default".into(),
        from: format!("file://{}", setup.store.path().display()),
        archives: vec![reliaburger::moves::RestoreChoice {
            volume: "/data".into(),
            manifest: setup.manifest.clone(),
        }],
        to: Some("f4".into()),
        node_is_off: Some("f3".into()),
    };
    let mut record = None;
    for _ in 0..40 {
        match client.restore_request(&command).await {
            Ok(accepted) => {
                record = Some(accepted);
                break;
            }
            // The new node's API address reaches the API's view a moment
            // after gossip calls it alive.
            Err(error) => eprintln!("restore not accepted yet: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let record = record.expect("restore accepted");
    let requested = tokio::time::Instant::now();
    let mut prepared = None;
    let mut last = MovePhase::Requested;
    let deadline = requested + Duration::from_secs(150);
    loop {
        let listing = client.moves().await.expect("move listing");
        let restored = listing.moves.iter().find(|m| m.id == record.id).cloned();
        let phase = restored.as_ref().map(|m| m.phase);
        if let Some(phase) = phase
            && phase != last
        {
            last = phase;
            prepared.get_or_insert(tokio::time::Instant::now());
            eprintln!(
                "restore: {phase} at +{:.1} s",
                requested.elapsed().as_secs_f64()
            );
        }
        if phase == Some(MovePhase::Completed) {
            break;
        }
        assert!(
            !matches!(
                phase,
                Some(MovePhase::Cancelled | MovePhase::RecoveryRequired | MovePhase::Released)
            ),
            "the restore failed: {restored:?}"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "the restore never completed: {restored:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        std::fs::read(volume_on("f4", "db").join("rows")).unwrap(),
        b"from the archive\n"
    );
    (requested, prepared.expect("the restore left requested"))
}

async fn tear_down_restore_setup(setup: RestoreSetup, n4: Node) {
    setup.root.cancel();
    for n in setup.nodes.iter().flatten().chain([&n4]) {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// #3310 review: the leader calls a home down once gossip has called it
/// dead for 30 s, whatever the move. A restore requested five seconds after
/// the home died, on a cluster whose Buns have run for longer than that,
/// waits out the rest; it's never taken on the strength of one fresh Dead
/// verdict (the first fix of #3310 did that, because its move loop read
/// only the live members and never saw a node go Dead).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_restore_requested_soon_after_its_home_died_waits_out_the_down_delay() {
    let down_after = reliaburger::bun::moves::DOWN_AFTER;
    let mut setup = restore_setup().await;
    tokio::time::sleep_until(setup.started + down_after + Duration::from_secs(5)).await;
    let dead_at = power_off_the_home(&mut setup).await;
    let n4 = start_the_fresh_target(&setup).await;
    tokio::time::sleep_until(dead_at + Duration::from_secs(5)).await;
    let (requested, prepared) = restore_onto_the_fresh_target(&setup).await;
    eprintln!(
        "requested {:.1} s and prepared {:.1} s after f3 died",
        (requested - dead_at).as_secs_f64(),
        (prepared - dead_at).as_secs_f64()
    );
    // f1's API drops a member once its gossip calls it dead; the leader's
    // own gossip may have called it so a moment before.
    assert!(
        prepared - dead_at >= down_after - Duration::from_secs(5),
        "taken {:?} after the home died, inside the down delay",
        prepared - dead_at
    );
    assert!(
        prepared - dead_at <= down_after + Duration::from_secs(10),
        "taken {:?} after the home died",
        prepared - dead_at
    );
    tear_down_restore_setup(setup, n4).await;
}

/// #3310: the clean-machine drill's restores sat in `requested` for about
/// 30 s before their target said it was ready, while the download, check
/// and unpack took 2 to 4 s. The homes were machines the recovered cluster
/// never saw, and the leader started its 30 s down clock when a move first
/// named them. Now a node a Bun's gossip never listed counts as gone from
/// that Bun's first look at its members.
///
/// db's home dies, and the two other nodes restart, so neither Bun ever saw
/// the home alive, as a recovered council's nodes don't. Once they have
/// watched gossip for the down delay, a fresh node joins and the operator
/// restores db onto it: the target takes it within a few seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_restore_from_a_home_this_cluster_never_saw_alive_is_taken_within_seconds() {
    let mut setup = restore_setup().await;
    power_off_the_home(&mut setup).await;
    for index in [0, 1] {
        stop_restore_node(&mut setup, index).await;
        setup.tokens[index] = setup.root.child_token();
    }
    for index in [0, 1] {
        setup.nodes[index] = Some(start_restore_node(&setup, index, true).await);
    }
    let restarted = tokio::time::Instant::now();
    let live: Vec<&Node> = setup.nodes.iter().flatten().collect();
    wait_for_a_leader(&live).await;
    let n4 = start_the_fresh_target(&setup).await;
    tokio::time::sleep_until(
        restarted + reliaburger::bun::moves::DOWN_AFTER + Duration::from_secs(3),
    )
    .await;
    let (requested, prepared) = restore_onto_the_fresh_target(&setup).await;
    assert!(
        prepared - requested < Duration::from_secs(6),
        "the fresh target took {:?} to take the restore",
        prepared - requested
    );
    tear_down_restore_setup(setup, n4).await;
}

/// A council of one node, leading, for the writer-lease restore tests.
async fn lease_test_leader() -> Arc<reliaburger::council::node::CouncilNode> {
    use reliaburger::council::log_store::MemLogStore;
    use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use reliaburger::council::state_machine::CouncilStateMachine;
    use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo};

    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let node = reliaburger::council::node::CouncilNode::new(
        1,
        CouncilConfig::default(),
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    node.initialize(std::collections::BTreeMap::from([(
        1u64,
        CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "leader".to_string()),
    )]))
    .await
    .unwrap();
    cluster_support::wait_until_leading(&node).await;
    Arc::new(node)
}

/// What a writer-lease restore test drives: the leader, `db`'s replica,
/// and the restore's id.
struct LeasedRestore {
    council: Arc<reliaburger::council::node::CouncilNode>,
    replica: reliaburger::moves::Replica,
    id: reliaburger::moves::MoveId,
}

/// `db`, with a standby, runs on `home`; the operator restores it onto
/// `target`, stating `home` is powered off.
///
/// A standby-protected app can't be placed on a macOS test cluster: its
/// standby needs Btrfs volumes, and its nodes a workload owner that
/// enforces the lease. So the app's spec and placement go into the
/// council directly, past apply's checks, and the test plays the nodes:
/// the home's renewals go through the leader's own renewal path
/// (`renew_locked`, as `POST /v1/moves/writer-leases/renew` calls it), and
/// the target's reports into the leader's reports. The leader's move loop
/// (`leader_round`) and the council are the real ones.
async fn leased_restore(home: &str, target: &str) -> LeasedRestore {
    use reliaburger::council::types::{CouncilResponse, RaftRequest};
    use reliaburger::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};

    let council = lease_test_leader().await;
    let db = AppId::new("db", "default");
    let spec: Box<reliaburger::config::app::AppSpec> = Box::new(
        toml::from_str(
            "image = 'db:v1'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
        )
        .unwrap(),
    );
    assert!(reliaburger::moves::writer_lease::standby_protected(&spec));
    council
        .write(RaftRequest::AppSpec {
            app_id: db.clone(),
            spec,
        })
        .await
        .unwrap();
    let expected_log_id = council.desired_state().await.last_applied_log;
    let placed = council
        .write(RaftRequest::SchedulingDecisions {
            expected_log_id,
            decisions: vec![SchedulingDecision {
                app_id: db.clone(),
                placements: vec![Placement {
                    node_id: NodeId::new(home),
                    resources: Resources::new(100, 0, 0),
                    ordinal: 0,
                }],
            }],
        })
        .await
        .unwrap();
    assert!(
        !matches!(placed, CouncilResponse::Refused { .. }),
        "{placed:?}"
    );
    let replica = reliaburger::moves::Replica {
        app: db,
        ordinal: 0,
    };
    let requested = council
        .write(RaftRequest::Move(Box::new(
            reliaburger::moves::MoveChange::Request {
                replica: replica.clone(),
                source: NodeId::new(home),
                target: NodeId::new(target),
                mode: reliaburger::moves::MoveMode::Restore,
                requested_by: "alice".into(),
                cause: reliaburger::moves::MoveCause::Operator,
                transport: reliaburger::moves::VolumeTransport::NodeCertificates,
                // Now: the leader caps a move's age by the record's clock.
                at_unix_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64,
                council_id: "lease-test".into(),
                restore: Some(Box::new(reliaburger::moves::RestoreSource {
                    from: "file:///backups".into(),
                    archives: vec![reliaburger::moves::RestoreArchive {
                        volume: "/data".into(),
                        manifest: "default/db/a/data/manifests/1-x.json".into(),
                        size_bytes: None,
                    }],
                    failure: None,
                    home_off: Some(home.into()),
                    app_stopped: false,
                    writer_lease_until_unix_ms: None,
                })),
            },
        )))
        .await
        .unwrap();
    assert!(
        !matches!(requested, CouncilResponse::Refused { .. }),
        "{requested:?}"
    );
    let id = council
        .desired_state()
        .await
        .moves
        .live_for(&replica)
        .expect("the restore is in flight")
        .id;
    // The target got ready and unpacked the archive at once.
    let mut reports = council.move_reports().lock().await;
    reports.insert(reliaburger::moves::node::MoveReport::Prepared {
        id,
        node: NodeId::new(target),
    });
    reports.insert(reliaburger::moves::node::MoveReport::Imported {
        id,
        epoch: 0,
        node: NodeId::new(target),
    });
    drop(reports);
    LeasedRestore {
        council,
        replica,
        id,
    }
}

impl LeasedRestore {
    /// The home renews its writer lease through the leader's renewal
    /// path; whether it was granted.
    async fn renew(&self, home: &str) -> bool {
        let council = &self.council;
        let recovery_epoch = council.desired_state().await.recovery_epoch;
        let replica = self.replica.clone();
        let renewed = reliaburger::moves::writer_lease::renew_locked(
            council.writer_contacts(),
            council.current_term(),
            &reliaburger::meat::types::NodeId::new(home),
            &[reliaburger::moves::node::ReplicaGrant {
                replica: replica.clone(),
                epoch: council.desired_state().await.moves.epoch(&replica),
            }],
            None,
            reliaburger::moves::writer_lease::RecoveryEpochs {
                leader: recovery_epoch,
                node_seen: recovery_epoch,
            },
            || async {
                vec![
                    council
                        .read_desired(|desired| {
                            reliaburger::moves::writer_lease::placement_view(desired, &replica)
                        })
                        .await,
                ]
            },
        )
        .await;
        if renewed.answer.granted.is_empty() {
            eprintln!("{home}'s renewal refused: {:?}", renewed.answer.refused);
        }
        !renewed.answer.granted.is_empty()
    }

    /// The restore's record now.
    async fn record(&self) -> reliaburger::moves::MoveRecord {
        self.council.desired_state().await.moves.records[&self.id].clone()
    }
}

/// #2114 (review of #3331): a restore of a standby-protected app on the
/// operator's word that its home is off doesn't activate while the home
/// may still hold its writer lease. A home that's only cut off runs the
/// app until its lease runs out, so the leader waits the lease and its
/// margin (80 s) from the home's last renewal before it hands the replica
/// to the target, and notes the wait on the record meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "slow writer-lease restore acceptance; run with make test-cluster"]
async fn a_protected_apps_restore_on_the_operators_word_waits_out_the_writer_lease() {
    use reliaburger::moves::MovePhase;
    let restore = leased_restore("a", "b").await;
    assert!(restore.renew("a").await, "the home's last renewal");
    let renewed = tokio::time::Instant::now();
    let bound = reliaburger::moves::writer_lease::SILENCE_BEFORE_FAILOVER;
    let mut watch = reliaburger::bun::moves::Watch::with_down_after(Duration::ZERO);
    let alive = [reliaburger::meat::types::NodeId::new("b")];
    let mut ready_at = None;
    let activated_at = loop {
        reliaburger::bun::moves::leader_round(&restore.council, &alive, &mut watch).await;
        let record = restore.record().await;
        match record.phase {
            MovePhase::StateReady => {
                ready_at.get_or_insert(renewed.elapsed());
            }
            phase if phase.activated() => break renewed.elapsed(),
            MovePhase::Requested | MovePhase::Prepared | MovePhase::SourceFenced => {}
            other => panic!("the restore ended {other}: {record:?}"),
        }
        assert!(
            renewed.elapsed() < bound + Duration::from_secs(30),
            "never activated: {record:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let ready_at = ready_at.expect("the restore waited in state-ready");
    eprintln!(
        "state-ready at +{:.1} s, activated at +{:.1} s after the home's last renewal",
        ready_at.as_secs_f64(),
        activated_at.as_secs_f64()
    );
    assert!(
        ready_at < Duration::from_secs(10),
        "the unpacked restore reached state-ready late"
    );
    assert!(
        activated_at >= bound,
        "activated {activated_at:?} after the home's last renewal, inside its lease and margin"
    );
    assert!(
        activated_at <= bound + Duration::from_secs(5),
        "activated {activated_at:?} after the home's last renewal"
    );
    let record = restore.record().await;
    assert!(
        record
            .restore
            .as_ref()
            .and_then(|source| source.writer_lease_until_unix_ms)
            .is_some(),
        "the wait was noted for `relish move status`: {record:?}"
    );
    assert_eq!(
        restore.council.desired_state().await.scheduling[&restore.replica.app][0].node_id,
        reliaburger::meat::types::NodeId::new("b"),
        "activation handed the replica to the target"
    );
    assert!(
        !restore.renew("a").await,
        "the old home's renewal is refused once the replica is the target's"
    );
}

/// #2114 (review of #3331): a home that keeps renewing its writer lease
/// isn't powered off, whatever the operator said. The restore never
/// activates, and the leader's ten-minute deadline cancels it saying so;
/// the home keeps its lease and the app.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "slow writer-lease restore acceptance; run with make test-cluster"]
async fn a_restore_whose_home_keeps_renewing_is_cancelled_as_not_powered_off() {
    use reliaburger::moves::MovePhase;
    let restore = leased_restore("a", "b").await;
    let mut watch = reliaburger::bun::moves::Watch::with_down_after(Duration::ZERO);
    let alive = [reliaburger::meat::types::NodeId::new("b")];
    let started = tokio::time::Instant::now();
    let deadline = Duration::from_millis(reliaburger::moves::plan::PREPARE_DEADLINE_MS);
    let mut last_renewal = None::<tokio::time::Instant>;
    // Each change of the noted end is one Raft entry (#3335).
    let mut noted = None;
    let mut notes = 0u64;
    let record = loop {
        // Every ten seconds, as Bun renews.
        if last_renewal.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) {
            assert!(restore.renew("a").await, "a renewal was refused");
            last_renewal = Some(tokio::time::Instant::now());
        }
        reliaburger::bun::moves::leader_round(&restore.council, &alive, &mut watch).await;
        let record = restore.record().await;
        let until = record
            .restore
            .as_ref()
            .and_then(|restore| restore.writer_lease_until_unix_ms);
        if until != noted {
            notes += 1;
            noted = until;
        }
        assert!(
            !record.phase.activated(),
            "activated while the home renews: {record:?}"
        );
        if record.phase == MovePhase::Cancelled {
            break record;
        }
        assert!(
            started.elapsed() < deadline + Duration::from_secs(60),
            "never cancelled: {record:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    // About one note a lease, not one a renewal (about 60).
    let leases = reliaburger::moves::plan::PREPARE_DEADLINE_MS
        / reliaburger::moves::writer_lease::SILENCE_BEFORE_FAILOVER.as_millis() as u64;
    assert!(
        notes <= leases + 2,
        "the wait was noted {notes} times, for {leases} leases"
    );
    let reason = record.reason.unwrap_or_default();
    assert!(reason.contains("isn't powered off"), "{reason}");
    assert!(reason.contains("a's writer lease"), "{reason}");
    assert!(
        restore.renew("a").await,
        "the home keeps its lease once the restore is cancelled"
    );
}

/// How big the sparse file is whose hash must outlast the source's hold
/// on an ask for its manifests (#3181). A hole reads back as zeros at
/// memory speed and SHA-256 is built optimised even in tests, so only size
/// slows the hash: this takes several seconds where the source answers
/// "still hashing" after two. It takes no disk, on either node.
const LONG_HASH_BYTES: u64 = 12 << 30;

/// A node certificate for `name`, from `hierarchy`.
fn node_certificate(
    hierarchy: &reliaburger::sesame::ca::CaHierarchy,
    name: &str,
    serial: u64,
) -> NodeCertificate {
    let (certificate_der, private_key_der, serial) = reliaburger::sesame::ca::issue_node_cert(
        name,
        reliaburger::sesame::types::SerialNumber(serial),
        &hierarchy.node.signing_keypair,
        &hierarchy.node.certificate_params,
    )
    .unwrap();
    let now = std::time::SystemTime::now();
    NodeCertificate {
        identity: reliaburger::sesame::identity_store::NodeIdentity {
            node_id: name.to_string(),
            certificate_der,
            private_key_der,
            serial,
            ca_generation: 0,
            trust: reliaburger::sesame::trust::TrustSet::single(
                hierarchy.node.ca.certificate_der.clone(),
                hierarchy.root.ca.certificate_der.clone(),
            ),
            node_ca_der: hierarchy.node.ca.certificate_der.clone(),
            root_ca_der: hierarchy.root.ca.certificate_der.clone(),
            not_before: now,
            not_after: now + Duration::from_secs(24 * 60 * 60),
        },
        ca_pem: reliaburger::sesame::identity::ca_bundle_pem(&[
            hierarchy.node.ca.certificate_der.clone(),
            hierarchy.root.ca.certificate_der.clone(),
        ]),
    }
}

/// #3181: a cold move on a cluster with node certificates, whose source
/// takes longer to hash the volume than it holds an ask for the manifests.
/// The target's asks go over mTLS with its node certificate and the
/// service token, through the same client, authorisation and `202` loop a
/// real cluster uses: the source answers `202 Accepted` while it hashes,
/// the leader hears the source's `Hashing` and notes it in the move's
/// record, a `Hashing` from any other node is refused, and the move
/// completes with the data in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_cold_move_over_node_certificates_waits_out_a_long_hash() {
    const SERVICE_TOKEN: &str = "placement-test-internal-service-identity";
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let hierarchy = reliaburger::sesame::ca::generate_ca_hierarchy("hash-loop", &[31; 32]).unwrap();
    let auth = NodeFaultAuth::admin("hash-loop-admin");
    let setup = |name: &str, serial| NodeSetup {
        node_certificate: Some(node_certificate(&hierarchy, name, serial)),
        ..NodeSetup::default()
    };
    let names = ["h1", "h2", "h3"];
    let n1 = start_node_with(
        names[0],
        base,
        vec![],
        &shutdown,
        Some(auth.clone()),
        setup(names[0], 10),
    )
    .await;
    let n2 = start_node_with(
        names[1],
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
        setup(names[1], 11),
    )
    .await;
    let n3 = start_node_with(
        names[2],
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
        setup(names[2], 12),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    // The council checks a peer's certificate against the CAs in its
    // security state, as `relish init` leaves them.
    let leader = nodes.iter().find(|n| *n.thinks_leader.borrow()).unwrap();
    leader
        .handle
        .council
        .as_ref()
        .unwrap()
        .write(reliaburger::council::RaftRequest::SecurityStateInit(
            Box::new(reliaburger::sesame::types::SecurityState {
                certificate_authorities: vec![hierarchy.root.ca.clone(), hierarchy.node.ca.clone()],
                next_serial: 100,
                ..Default::default()
            }),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;

    let db = r#"
        [app.db]
        image = "db:v1"
        command = ["sleep", "600"]
        [[app.db.volumes]]
        path = "/data"
    "#;
    let source = apply_until_live(&n1, &nodes, db, "db").await;
    assert_eq!(source.len(), 1, "{source:?}");
    let source = source[0].clone();
    let volume = volume_on(&source, "db");
    let provisioned = wait_until(Duration::from_secs(15), || volume.is_dir()).await;
    assert!(provisioned, "{} was never provisioned", volume.display());
    acknowledged_write(&volume.join("ledger"), b"write 1\n");
    std::fs::File::create(volume.join("table"))
        .unwrap()
        .set_len(LONG_HASH_BYTES)
        .unwrap();

    let target = names.into_iter().find(|name| *name != source).unwrap();
    let node_named = |name: &str| *nodes.iter().find(|n| n.name == name).unwrap();
    let record = n1
        .client
        .move_request(&reliaburger::moves::MoveCommand {
            app: "db".into(),
            namespace: "default".into(),
            replica: None,
            to: target.to_string(),
            mode: reliaburger::moves::MoveMode::Cold,
        })
        .await
        .expect("move accepted");
    assert!(record.carries_volumes, "{record:?}");
    let as_target = reliaburger::sesame::mtls::build_cluster_http_client(
        &node_certificate(&hierarchy, target, 12).identity,
        reliaburger::sesame::mtls::CrlHandle::default(),
    )
    .unwrap();
    let source_api = format!("https://127.0.0.1:{}", node_named(&source)._wired.api_port);
    let leader_api = |node: &Node| format!("https://127.0.0.1:{}", node._wired.api_port);

    let mut answered_not_yet = false;
    let mut noted_hashing = false;
    let mut forged_refused = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the move never completed: 202 {answered_not_yet}, noted {noted_hashing}"
        );
        let listing = n1.client.moves().await.expect("move listing");
        let moving = listing
            .moves
            .iter()
            .find(|m| m.id == record.id)
            .cloned()
            .unwrap();
        assert!(
            !matches!(
                moving.phase,
                reliaburger::moves::MovePhase::Cancelled
                    | reliaburger::moves::MovePhase::RecoveryRequired
                    | reliaburger::moves::MovePhase::Released
            ),
            "the move failed: {moving:?}"
        );
        if moving.phase == reliaburger::moves::MovePhase::Completed {
            break;
        }
        noted_hashing |= moving.phase == reliaburger::moves::MovePhase::SourceFenced
            && moving
                .transfer
                .is_some_and(|t| t.stage == reliaburger::moves::TransferStage::Hashing);
        if moving.phase == reliaburger::moves::MovePhase::SourceFenced && !answered_not_yet {
            // Ask as the target does: its certificate, the service token.
            let asked = as_target
                .get(format!("{source_api}/v1/moves/{}/volumes", record.id))
                .bearer_auth(SERVICE_TOKEN)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .expect("the source answers over mTLS");
            // The source hasn't polled the fenced move yet.
            if asked.status() == reqwest::StatusCode::CONFLICT {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            assert_eq!(
                asked.status(),
                reqwest::StatusCode::ACCEPTED,
                "the source must still be hashing {LONG_HASH_BYTES} bytes two seconds in: {}",
                asked.text().await.unwrap_or_default()
            );
            let body: serde_json::Value = asked.json().await.unwrap();
            assert!(body["hashing"]["bytes"].as_u64().unwrap() > 0, "{body}");
            answered_not_yet = true;
        }
        if moving.phase == reliaburger::moves::MovePhase::SourceFenced && !forged_refused {
            // `Hashing` comes from the source; the target can't send one,
            // and no node can speak for another.
            let leader = nodes.iter().find(|n| *n.thinks_leader.borrow()).unwrap();
            let forged = |from: &str| {
                serde_json::json!({
                    "node": from,
                    "reports": [{
                        "report": "hashing", "id": record.id.0, "node": from,
                        "bytes": 1u64 << 40, "entries": 1, "done": false,
                        "started_at_unix_ms": 1,
                    }],
                })
            };
            let posted = as_target
                .post(format!("{}/v1/moves/report", leader_api(leader)))
                .bearer_auth(SERVICE_TOKEN)
                .json(&forged(target))
                .send()
                .await
                .unwrap();
            if posted.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                continue; // leadership moved between the two reads
            }
            let answer: serde_json::Value = posted.json().await.unwrap();
            assert_eq!(answer["kept"], 0, "{answer}");
            assert_eq!(answer["dropped"], 1, "{answer}");
            let impersonated = as_target
                .post(format!("{}/v1/moves/report", leader_api(leader)))
                .bearer_auth(SERVICE_TOKEN)
                .json(&forged(&source))
                .send()
                .await
                .unwrap();
            assert_eq!(impersonated.status(), reqwest::StatusCode::FORBIDDEN);
            forged_refused = true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(answered_not_yet, "the source never answered 202");
    assert!(noted_hashing, "the leader never noted the source hashing");
    assert!(forged_refused, "the forged reports were never tried");

    let moved = volume_on(target, "db");
    assert_eq!(std::fs::read(moved.join("ledger")).unwrap(), b"write 1\n");
    assert_eq!(
        std::fs::metadata(moved.join("table")).unwrap().len(),
        LONG_HASH_BYTES
    );
    let mut live = Vec::new();
    for _ in 0..60 {
        live = nodes_with_live(&nodes, "db").await;
        if live == [target.to_string()] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(live, vec![target.to_string()]);

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// #657's exit test: drain a node running a journaling volume app with
/// `--move-volumes`, and every write the app acknowledged is on the node it
/// moved to, whole. The app appends one journal entry at a time to its
/// volume, syncs, and only then logs the entry as acknowledged in a file
/// outside the volume; it keeps writing through the drain until the move
/// stops it, and on the target it carries on from the entries it finds.
/// The drain itself, as the API reports it, finishes.
///
/// #659: while the move runs, `relish wtf` has the drain as a note that
/// counts the replica moving cold, never as blocked; afterwards the
/// timeline holds the leader's choice of a target and the move's life, and
/// the node is recorded drained only after the move completed.
async fn drain_exit_test(size: Option<&str>, root: Option<std::path::PathBuf>) {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let setup = || NodeSetup {
        data_root: root.clone(),
        ..NodeSetup::default()
    };
    let n1 = start_node_with("j1", base, vec![], &shutdown, None, setup()).await;
    let n2 = start_node_with("j2", base + 4, vec![local(base)], &shutdown, None, setup()).await;
    let n3 = start_node_with("j3", base + 8, vec![local(base)], &shutdown, None, setup()).await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let data_root = root.clone().unwrap_or_else(|| data_root().to_path_buf());
    let volume_on = |node: &str| data_root.join(node).join("volumes/default/db/data");

    let outside = tempfile::tempdir().unwrap();
    let acks = outside.path().join("acknowledged");
    let size_line = size.map_or(String::new(), |size| format!("size = \"{size}\"\n"));
    let db = format!(
        r#"
        [app.db]
        image = "db:v1"
        command = ["/bin/sh", "-c", "v=$RELIABURGER_TEST_MOUNT_DATA; mkdir -p $v/journal; i=$(ls $v/journal | wc -l); while :; do i=$((i+1)); echo \"write $i\" > $v/journal/$i; sync; echo $i >> $ACKS; sleep 0.05; done"]
        [app.db.env]
        ACKS = "{}"
        [[app.db.volumes]]
        path = "/data"
        {size_line}
    "#,
        acks.display()
    );
    let source = apply_until_live(&n1, &nodes, &db, "db").await[0].clone();
    let acknowledged = || -> Vec<u64> {
        std::fs::read_to_string(&acks)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    };
    let writing = wait_until(Duration::from_secs(20), || acknowledged().len() >= 20).await;
    assert!(writing, "the app never acknowledged 20 writes on {source}");

    let leader = nodes
        .iter()
        .find(|n| *n.thinks_leader.borrow())
        .map(|n| n.handle.council.clone().unwrap())
        .unwrap();
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let response = leader
        .write(reliaburger::council::RaftRequest::DrainStart {
            node_id: source.clone(),
            set_by: "alice".into(),
            started_at_unix_secs: started,
            timeout_secs: 600,
            force: false,
            move_volumes: true,
        })
        .await
        .unwrap();
    assert!(
        !matches!(
            response,
            reliaburger::council::CouncilResponse::Refused { .. }
        ),
        "{response:?}"
    );

    // The drain, as the API reports it, finishes, with the app on another
    // node, moved by a move the drain asked for.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut drained = None;
    let mut last = String::new();
    let mut cold_notes: Vec<String> = Vec::new();
    while tokio::time::Instant::now() < deadline {
        let live = nodes_with_live(&nodes, "db").await;
        assert!(live.len() <= 1, "db runs on {live:?} at once");
        // One look at `wtf` while the replica moves is enough; after it,
        // the loop keeps its pace for the two-copies check.
        if cold_notes.is_empty()
            && let Ok(inputs) = reliaburger::relish::wtf::collect(&n1.client, None).await
        {
            let report = reliaburger::relish::wtf::diagnose(&inputs);
            assert!(
                !report
                    .warnings
                    .iter()
                    .any(|finding| finding.id == "drain-blocked"),
                "a replica that moves cold doesn't block its drain: {:#?}",
                report.warnings
            );
            cold_notes.extend(
                report
                    .ok
                    .iter()
                    .filter(|ok| ok.id == "cordons" && ok.description.contains("moving cold"))
                    .map(|ok| ok.description.clone()),
            );
        }
        // The drain as the leader answers it: its desired state and the
        // drained node's fresh report, as the API's status route reads
        // them. These nodes run no task executor, so no job chunks: the
        // route itself would wait for a task sync that never comes.
        let leading = nodes.iter().find(|n| *n.thinks_leader.borrow()).unwrap();
        let desired = leading
            .handle
            .council
            .as_ref()
            .unwrap()
            .desired_state()
            .await;
        let activity = reliaburger::cluster::drain::node_activity(
            &leading._wired.aggregated_rx.borrow(),
            &reliaburger::meat::NodeId::new(&source),
            Some(Default::default()),
            reliaburger::cluster::drain::NodePresence::Present,
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let status = reliaburger::cluster::drain::status(&desired, &source, now, activity);
        last = format!("{live:?} {status:?}");
        if let Some(status) = status
            && status.phase == reliaburger::cluster::drain::DrainPhase::Drained
            && live.len() == 1
            && live[0] != source
        {
            drained = Some(live[0].clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let target = drained.unwrap_or_else(|| panic!("the drain never finished: {last}"));
    let listing = n1.client.moves().await.unwrap();
    let moved = listing
        .moves
        .iter()
        .find(|m| m.source.0 == source && m.phase == reliaburger::moves::MovePhase::Completed)
        .expect("the drain's move completed");
    assert_eq!(moved.requested_by, format!("drain {source}"));
    assert_eq!(
        moved.cause,
        reliaburger::moves::MoveCause::Drain {
            node: source.clone()
        }
    );
    assert_eq!(moved.target.0, target);

    // The app carries on on the target; then every write it acknowledged,
    // before the drain, during it and after, is there, whole.
    let before = acknowledged().len();
    let resumed = wait_until(Duration::from_secs(30), || {
        acknowledged().len() >= before + 5
    })
    .await;
    assert!(resumed, "the app never wrote again on {target}");
    let journal = volume_on(&target).join("journal");
    for entry in acknowledged() {
        let contents = std::fs::read_to_string(journal.join(entry.to_string()))
            .unwrap_or_else(|error| panic!("acknowledged write {entry} is missing: {error}"));
        assert_eq!(
            contents,
            format!("write {entry}\n"),
            "write {entry} is torn"
        );
    }

    // #659: what `wtf` said while the replica moved.
    let note = cold_notes
        .first()
        .expect("wtf never showed the drain with its replica moving cold");
    assert!(
        note.starts_with(&format!("node {source} is draining (started by alice at "))
            && note.contains("1 replica moving cold"),
        "{note}"
    );
    assert!(
        note.contains(&format!("moving cold to {target} ("))
            || note.contains("moving cold (no move yet: "),
        "{note}"
    );

    // #659: the timeline. The leader's loop is a tick behind the council,
    // so wait for it to record the node drained.
    use reliaburger::bun::events::{ClusterEvent, EventKind};
    let change = |event: &ClusterEvent| event.details.get("change").cloned().unwrap_or_default();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let recorded = loop {
        let view = n1.client.events(1_000).await.expect("events");
        let drained = view.events.iter().any(|event| {
            event.kind == EventKind::Drain
                && event.node.as_deref() == Some(source.as_str())
                && change(event) == "drained"
        });
        if drained {
            break view.events;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the timeline never recorded {source} drained: {:#?}",
            view.events
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let of_move: Vec<&ClusterEvent> = recorded
        .iter()
        .filter(|event| event.kind == EventKind::Move)
        .collect();
    let changes: Vec<String> = of_move.iter().map(|event| change(event)).collect();
    assert_eq!(
        changes,
        ["requested", "activated", "completed"],
        "{of_move:#?}"
    );
    for event in &of_move {
        assert_eq!(event.app.as_deref(), Some("db"), "{event:?}");
        assert_eq!(event.details["drain"], source, "the drain's move");
        assert_eq!(event.details["source"], source);
        assert_eq!(event.details["target"], target);
        assert_eq!(event.details["workloads"], "db@default");
    }
    assert!(
        of_move[0]
            .message
            .contains(&format!("requested by the drain of {source}: default__db-0 from {source} to {target}, cold, with its volume")),
        "{}",
        of_move[0].message
    );
    let id = &of_move[0].details["move"];
    let chosen = recorded
        .iter()
        .find(|event| {
            event.details.get("rule").map(String::as_str) == Some("placement.move_target")
        })
        .expect("the leader's choice of a target is in the timeline");
    assert_eq!(chosen.details["draining"], source);
    assert_eq!(&chosen.details["move"], id);
    assert!(
        chosen.details["default__db-0"].starts_with(&format!("{target}: ")),
        "{chosen:?}"
    );
    let of_drain: Vec<&ClusterEvent> = recorded
        .iter()
        .filter(|event| event.kind == EventKind::Drain)
        .collect();
    assert_eq!(
        of_drain[0].message,
        format!("drain of {source} started: 1 replica to move cold"),
    );
    // Drained is said after the move completed, never before.
    let position = |wanted: &str, kind: EventKind| {
        recorded
            .iter()
            .position(|event| event.kind == kind && change(event) == wanted)
            .unwrap()
    };
    assert!(
        position("completed", EventKind::Move) < position("drained", EventKind::Drain),
        "{recorded:#?}"
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
    // A sized volume is a loop image mounted under the nodes' data, and
    // loop mounts outlive their app: unmount every copy (the live ones, the
    // tombstone), or the scratch directory can't be removed. As root a
    // workload's identity directory is a tmpfs mount too.
    if size.is_some() {
        for node in ["j1", "j2", "j3"] {
            let volumes = data_root.join(node).join("volumes");
            let mounted = std::fs::read_dir(volumes.join("default/db"))
                .into_iter()
                .chain(std::fs::read_dir(volumes.join(".identity")))
                .flatten()
                .flatten();
            for entry in mounted {
                if entry.path().is_dir() {
                    let _ = std::process::Command::new("umount")
                        .arg(entry.path())
                        .status();
                }
            }
        }
    }
}

/// #3221: a drain moves `web`'s replica off a node, and that node retires
/// it. Other nodes route to the replica directly, so it must keep running
/// until they have dropped it. The soak saw the opposite: the drained node
/// stopped its replica at once, a WebSocket another node's ingress had
/// spliced to it ended in a bare EOF, and that node's next handshake was
/// still routed to the stopped replica (a 502). This checks the order: the
/// moment the drained replica's process is gone, no other node still names
/// it as a backend.
///
/// The wait goes through the leader's producer release, which a node takes
/// only with durable discovery ownership, as a runc node with eBPF has; so
/// the nodes here run with node certificates and `producer_release` on
/// (#3275). On the process runtime's plain wiring the test can't see the
/// fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_drained_replica_stops_only_after_every_other_node_drops_it() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let hierarchy =
        reliaburger::sesame::ca::generate_ca_hierarchy("drain-order", &[32; 32]).unwrap();
    let auth = NodeFaultAuth::admin("drain-order-admin");
    let setup = |name: &str, serial| NodeSetup {
        node_certificate: Some(node_certificate(&hierarchy, name, serial)),
        producer_release: true,
        process_only: true,
        ..NodeSetup::default()
    };
    let n1 = start_node_with(
        "wd1",
        base,
        vec![],
        &shutdown,
        Some(auth.clone()),
        setup("wd1", 10),
    )
    .await;
    let n2 = start_node_with(
        "wd2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
        setup("wd2", 11),
    )
    .await;
    let n3 = start_node_with(
        "wd3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
        setup("wd3", 12),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    // The leader checks a releasing node's certificate against the CAs in
    // its security state, as `relish init` leaves them.
    let leader = nodes.iter().find(|n| *n.thinks_leader.borrow()).unwrap();
    leader
        .handle
        .council
        .as_ref()
        .unwrap()
        .write(reliaburger::council::RaftRequest::SecurityStateInit(
            Box::new(reliaburger::sesame::types::SecurityState {
                certificate_authorities: vec![hierarchy.root.ca.clone(), hierarchy.node.ca.clone()],
                next_serial: 100,
                ..Default::default()
            }),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let port = cluster_support::listening_port();
    let web = format!(
        r#"
        [app.web]
        script = "while true; do sleep 0.3; done"
        port = {port}
        replicas = 2
    "#
    );
    assert_listening_on_app_ports(&reliaburger::config::Config::parse(&web).unwrap());

    // Two running replicas, and a node that routes to the one we drain.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut last_apply: Option<tokio::time::Instant> = None;
    let mut last = String::new();
    let (source, instance, pid, observer) = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "web never ran two routed replicas: {last}"
        );
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let config = reliaburger::config::Config::parse(&web).unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut running = Vec::new();
        for node in nodes {
            if let Ok(statuses) = node.client.status().await
                && let Some(status) = statuses
                    .into_iter()
                    .find(|s| s.app_name == "web" && s.is_ready())
                && let Some(pid) = status.pid
            {
                running.push((node, status.id, pid));
            }
        }
        last = format!(
            "running {:?}",
            running
                .iter()
                .map(|(node, id, _)| format!("{}/{id}", node.name))
                .collect::<Vec<_>>()
        );
        if running.len() != 2 {
            continue;
        }
        let (source, instance, pid) = running.remove(0);
        let observer = nodes
            .iter()
            .copied()
            .find(|node| node.name != source.name)
            .unwrap();
        last += &format!(
            "; {} resolves {:?}",
            observer.name,
            observer.client.resolve("web").await
        );
        if routes_to(observer, &source.name).await {
            break (source, instance, pid, observer);
        }
    };

    let leader = nodes
        .iter()
        .find(|n| *n.thinks_leader.borrow())
        .map(|n| n.handle.council.clone().unwrap())
        .unwrap();
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let response = leader
        .write(reliaburger::council::RaftRequest::DrainStart {
            node_id: source.name.clone(),
            set_by: "alice".into(),
            started_at_unix_secs: started,
            timeout_secs: 600,
            force: false,
            move_volumes: false,
        })
        .await
        .unwrap();
    assert!(
        !matches!(
            response,
            reliaburger::council::CouncilResponse::Refused { .. }
        ),
        "{response:?}"
    );

    // Read the process first, then the view: a view read after the exit
    // that still names the replica is a node routing to a stopped backend.
    let pid = nix::unistd::Pid::from_raw(pid as i32);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let still_routed = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the drain never stopped {instance} on {}",
            source.name
        );
        if nix::sys::signal::kill(pid, None).is_err() {
            break routes_to(observer, &source.name).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
    assert!(
        !still_routed,
        "{} stopped {instance} while {} still routed to it",
        source.name, observer.name
    );
}

/// Whether `node`'s installed view of `web` has a backend on `source`. A
/// view names another node's backend `NODE:ADDRESS:PORT`.
async fn routes_to(node: &Node, source: &str) -> bool {
    let prefix = format!("{source}:");
    node.client.resolve("web").await.is_ok_and(|answer| {
        answer
            .backends
            .iter()
            .any(|backend| backend.instance_id.starts_with(&prefix))
    })
}

/// #657's exit test on plain directories.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn draining_with_move_volumes_carries_every_acknowledged_write() {
    drain_exit_test(None, None).await;
}

/// #657's exit test on loop-ext4 volumes: sized, as root on Linux.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires Linux root for loop volumes; run with make test-linux"]
async fn drain_exit_on_a_loop_volume_carries_every_acknowledged_write() {
    assert!(nix::unistd::geteuid().is_root(), "needs root");
    drain_exit_test(Some("64Mi"), None).await;
}

/// #657's exit test on Btrfs: the nodes keep their data on a Btrfs
/// filesystem, so the sized volume is a subvolume under a quota.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
async fn btrfs_drain_exit_carries_every_acknowledged_write() {
    assert!(nix::unistd::geteuid().is_root(), "needs root");
    assert!(
        std::env::var("RELIABURGER_BTRFS_TESTS").is_ok(),
        "set RELIABURGER_BTRFS_TESTS=1 after provisioning Btrfs tools and root access"
    );
    let scratch = tempfile::tempdir().unwrap();
    let image = scratch.path().join("btrfs.img");
    let mount = scratch.path().join("mnt");
    std::fs::create_dir_all(&mount).unwrap();
    for (program, args) in [
        ("truncate", vec!["-s", "2G", image.to_str().unwrap()]),
        ("mkfs.btrfs", vec!["-q", image.to_str().unwrap()]),
        (
            "mount",
            vec![
                "-o",
                "loop",
                image.to_str().unwrap(),
                mount.to_str().unwrap(),
            ],
        ),
    ] {
        let status = std::process::Command::new(program)
            .args(&args)
            .status()
            .unwrap();
        assert!(status.success(), "{program} {args:?} failed");
    }
    drain_exit_test(Some("64Mi"), Some(mount.clone())).await;
    let _ = std::process::Command::new("umount")
        .arg("-l")
        .arg(&mount)
        .status();
}

/// #657 step 4 (step 2 review, S2-5): a source outside the council (a
/// plain worker, with no Raft seat) serves its volume from the move as the
/// leader handed it out. With one voter, two of the three nodes are
/// seatless, so of two moves in a row at least one leaves a seatless
/// source, and the data survives both.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_seatless_source_carries_a_volume_to_another_node() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let setup = || NodeSetup {
        council_size_cap: Some(1),
        ..NodeSetup::default()
    };
    let n1 = start_node_with("w1", base, vec![], &shutdown, None, setup()).await;
    let n2 = start_node_with("w2", base + 4, vec![local(base)], &shutdown, None, setup()).await;
    let n3 = start_node_with("w3", base + 8, vec![local(base)], &shutdown, None, setup()).await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let leader = nodes
        .iter()
        .find(|n| *n.thinks_leader.borrow())
        .map(|n| n.name.clone())
        .unwrap();

    let db = r#"
        [app.db]
        image = "db:v1"
        command = ["sleep", "600"]
        [[app.db.volumes]]
        path = "/data"
    "#;
    let first = apply_until_live(&n1, &nodes, db, "db").await[0].clone();
    let volume = volume_on(&first, "db");
    let provisioned = wait_until(Duration::from_secs(15), || volume.is_dir()).await;
    assert!(provisioned, "{} was never provisioned", volume.display());
    acknowledged_write(&volume.join("ledger"), b"write 1\n");

    // One voter: the other two nodes have no Raft seat.
    let voters = n1
        ._wired
        .metrics_rx
        .borrow()
        .membership_config
        .membership()
        .voter_ids()
        .count();
    assert_eq!(voters, 1, "the council cap seats one voter");

    // Two moves in a row through all three nodes: two distinct sources,
    // and with one voter at least one of them is seatless.
    let mut at = first;
    let mut visited = vec![at.clone()];
    for _ in 0..2 {
        let next = ["w1", "w2", "w3"]
            .into_iter()
            .find(|name| !visited.iter().any(|seen| seen == name))
            .unwrap();
        move_until_completed(&n1, &nodes, "db", next).await;
        assert_eq!(
            std::fs::read(volume_on(next, "db").join("ledger")).unwrap(),
            b"write 1\n",
            "the data reached {next} from {at}"
        );
        at = next.to_string();
        visited.push(at.clone());
    }
    let seatless_source = visited[..2].iter().find(|source| **source != leader);
    assert!(seatless_source.is_some(), "{visited:?}, voter {leader}");

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_stopped_volume_app_starts_again_on_the_node_that_holds_its_volume() {
    let shutdown = CancellationToken::new();

    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_labelled_node("v1", base, vec![], &shutdown, &[("zone", "a")]).await;
    let n2 = start_labelled_node(
        "v2",
        base + 4,
        vec![local(base)],
        &shutdown,
        &[("zone", "b")],
    )
    .await;
    let n3 = start_labelled_node(
        "v3",
        base + 8,
        vec![local(base)],
        &shutdown,
        &[("zone", "b")],
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Pinned to zone b, db lands on v2, which then holds its volume.
    let pinned = r#"
        [app.db]
        image = "app:v1"
        command = ["sleep", "600"]

        [app.db.placement]
        required = ["zone=b"]

        [[app.db.volumes]]
        path = "/data"
    "#;
    let home = apply_until_live(&n1, &nodes, pinned, "db").await;
    assert_eq!(home, ["v2"]);

    // Unpinned, every node is empty and the scheduler's own choice would be
    // v1, the lowest node id.
    stop_until_gone(&n1, &nodes, "db").await;
    let unpinned = r#"
        [app.db]
        image = "app:v1"
        command = ["sleep", "600"]

        [[app.db.volumes]]
        path = "/data"
    "#;
    let back = apply_until_live(&n1, &nodes, unpinned, "db").await;
    assert_eq!(back, home, "db must start again where its volume is");

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// The managed-volume directory of `app` on the wired node `name`.
fn volume_root(name: &str, app: &str) -> std::path::PathBuf {
    data_root()
        .join(name)
        .join("volumes")
        .join("default")
        .join(app)
}

/// #423: an external tester restarted bun on the node holding a volume
/// app's data, and within ten seconds the app was running on another node
/// on an empty volume. A graceful stop announces Left over gossip, and the
/// leader treated Left like a lost node: it dropped the placement and let
/// the scheduler pick a new home. A restart must never move a volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn restarting_bun_on_a_volume_apps_node_never_moves_the_app() {
    let root = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let ports = [("h1", base), ("h2", base + 4), ("h3", base + 8)];
    let zones = [[("zone", "a")], [("zone", "b")], [("zone", "b")]];
    let tokens: Vec<CancellationToken> = (0..3).map(|_| root.child_token()).collect();
    let mut nodes: Vec<Option<Node>> = Vec::new();
    for (index, (name, port)) in ports.iter().enumerate() {
        let seeds = if index == 0 {
            vec![]
        } else {
            vec![local(ports[0].1)]
        };
        nodes.push(Some(
            start_labelled_node(name, *port, seeds, &tokens[index], &zones[index]).await,
        ));
    }
    {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let ready = wait_until(Duration::from_secs(30), || {
            live.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await;
        assert!(ready, "no leader elected");
    }
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Pinned to zone b, db lands on h2 or h3; the other zone-b node is where
    // a wrong move would take it.
    let manifest = r#"
        [app.db]
        image = "app:v1"
        command = ["sleep", "600"]

        [app.db.placement]
        required = ["zone=b"]

        [[app.db.volumes]]
        path = "/data"
    "#;
    let home = {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        apply_until_live(live[0], &live, manifest, "db").await
    };
    assert_eq!(home.len(), 1, "db runs once: {home:?}");
    let home_index = ports.iter().position(|(n, _)| *n == home[0]).unwrap();
    let (home_name, home_port) = ports[home_index];
    let volume = volume_root(home_name, "db").join("data");
    // `apply_until_live` counts a pending instance, which is listed before
    // the off-loop provisioning has created its volume; on a loaded host
    // that can take more than a turn (#2024).
    let provisioned = wait_until(Duration::from_secs(45), || volume.is_dir()).await;
    assert!(provisioned, "{home_name} never provisioned db's volume");
    let marker = volume.join("marker");
    std::fs::write(&marker, b"written before the restart").unwrap();
    let observer_index = if home_index == 0 { 1 } else { 0 };

    // `systemctl restart bun`: SIGTERM cancels the node's shutdown token.
    let stopped = nodes[home_index].take().unwrap();
    tokens[home_index].cancel();
    if let Some(council) = &stopped.handle.council {
        council.shutdown().await.ok();
    }
    drop(stopped);
    let observer = nodes[observer_index].as_ref().unwrap();
    let left = wait_until(Duration::from_secs(15), || {
        peer_state(observer, home_name) != Some(reliaburger::mustard::state::NodeState::Alive)
    })
    .await;
    assert!(left, "{home_name} never left gossip");

    // A slow restart: give the leader well past gossip's suspicion and
    // dead timeouts to make the wrong call.
    let window = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < window {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let elsewhere = nodes_with_live(&live, "db").await;
        assert!(
            elsewhere.is_empty(),
            "db started on {elsewhere:?} while {home_name}, which holds its volume, restarted"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Status, inspect, the dashboard and wtf all read this to say what the
    // app waits for.
    let desired = observer.client.desired_apps().await.unwrap();
    let db = desired.iter().find(|app| app.app == "db").unwrap();
    let problem = db.volume_home_problem.problem().unwrap();
    assert_eq!(problem.node, home_name);
    assert_eq!(
        problem.code,
        reliaburger::cluster::home_problem::HomeProblemCode::Away
    );

    let restart_token = root.child_token();
    nodes[home_index] = Some(
        restart_labelled_node(
            home_name,
            home_port,
            vec![local(ports[observer_index].1)],
            &restart_token,
            &zones[home_index],
        )
        .await,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let running = nodes_with_live(&live, "db").await;
        if running == [home_name.to_string()] {
            break;
        }
        assert!(
            running.iter().all(|n| n == home_name),
            "db started on {running:?} instead of its home {home_name}"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "db never came back on {home_name}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        std::fs::read(&marker).unwrap(),
        b"written before the restart",
        "db's data is still in its volume"
    );
    for (index, (name, _)) in ports.iter().enumerate() {
        if index != home_index {
            assert!(
                !volume_root(name, "db").exists(),
                "{name} provisioned a second, empty volume for db"
            );
        }
    }

    root.cancel();
    for node in nodes.iter().flatten() {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// Live `web` instances per node, by node name.
async fn live_web_per_node(nodes: &[&Node]) -> std::collections::BTreeMap<String, u32> {
    let mut per_node = std::collections::BTreeMap::new();
    for node in nodes {
        if let Ok(statuses) = node.client.status().await {
            let live = statuses
                .iter()
                .filter(|s| {
                    s.app_name == "web"
                        && !matches!(s.state.as_str(), "stopped" | "stopping" | "failed")
                })
                .count();
            if live > 0 {
                per_node.insert(node.name.clone(), u32::try_from(live).unwrap());
            }
        }
    }
    per_node
}

/// The pids of `node`'s running `web` replicas.
async fn web_pids(node: &Node) -> Vec<u32> {
    node.client
        .status()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.app_name == "web" && s.is_ready())
        .filter_map(|s| s.pid)
        .collect()
}

/// #2608: the Wyse lab ran `systemctl restart reliaburger` on the leader,
/// the seedless node that bootstrapped the cluster, while it ran half of a
/// six-replica app. Its Bun stopped them, as a graceful stop does, and was
/// back five seconds later. The report said nothing brought them back for
/// three and a half minutes while `relish status` said HEALTHY.
///
/// Here, as in the lab's other runs, a new leader is elected while the
/// restarted node is still Left in gossip, so it re-places that node's
/// replicas on the others. The replicas must come back within the window,
/// the committed placements must name exactly the nodes that run them, and
/// the summary `relish status` reads must count every replica. This passed
/// every run: the lab's run 1 most likely went the same way, onto wyse-2,
/// with the evidence lost when wyse-2 restarted (events live in memory).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn restarting_bun_on_the_leader_brings_its_replicas_back() {
    let root = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let ports = [("lr1", base), ("lr2", base + 4), ("lr3", base + 8)];
    let tokens: Vec<CancellationToken> = (0..3).map(|_| root.child_token()).collect();
    let mut nodes: Vec<Option<Node>> = Vec::new();
    for (index, (name, port)) in ports.iter().enumerate() {
        let seeds = if index == 0 {
            vec![]
        } else {
            vec![local(ports[0].1)]
        };
        nodes.push(Some(
            start_labelled_node(name, *port, seeds, &tokens[index], &[]).await,
        ));
    }
    let leader_index = {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let ready = wait_until(Duration::from_secs(30), || {
            live.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await;
        assert!(ready, "no leader elected");
        tokio::time::sleep(Duration::from_secs(3)).await;
        live.iter()
            .position(|n| *n.thinks_leader.borrow())
            .expect("a leader")
    };
    let (leader_name, leader_port) = ports[leader_index];

    let config = reliaburger::config::Config::parse(
        r#"
        [app.web]
        script = "while true; do echo tick from $$; sleep 0.3; done"
        replicas = 6
    "#,
    )
    .unwrap();
    {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut last_apply: Option<tokio::time::Instant> = None;
        while running_web_instances(&live).await < 6 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "web never ran six replicas"
            );
            if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
                let _ =
                    tokio::time::timeout(Duration::from_secs(15), live[0].client.apply(&config))
                        .await;
                last_apply = Some(tokio::time::Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let before = {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        live_web_per_node(&live).await
    };
    assert!(
        before.contains_key(leader_name),
        "the leader {leader_name} runs no replica to lose: {before:?}"
    );

    // The lab's council had three voters for hours. Losing the leader of
    // a council still growing to three can leave the survivors without a
    // quorum, which is another test's business.
    {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let settled = wait_until(Duration::from_secs(60), || {
            council_membership_settled(&live, 3)
        })
        .await;
        assert!(settled, "the council never settled on three voters");
    }
    let old_pids = web_pids(nodes[leader_index].as_ref().unwrap()).await;
    // `systemctl restart reliaburger`: SIGTERM stops the node's workloads,
    // and the service manager starts it again on the same data directory.
    let stopped = nodes[leader_index].take().unwrap();
    tokens[leader_index].cancel();
    if let Some(council) = &stopped.handle.council {
        council.shutdown().await.ok();
    }
    drop(stopped);
    let survivors: Vec<u32> = old_pids
        .iter()
        .copied()
        .filter(|pid| nix::sys::signal::kill(nix::unistd::Pid::from_raw(*pid as i32), None).is_ok())
        .collect();
    assert!(
        survivors.is_empty(),
        "{leader_name}'s stop left replicas {survivors:?} of {old_pids:?} running"
    );
    // wyse-1's Bun took five seconds to stop and was serving again ten
    // seconds after the restart began, by when wyse-2 led.
    tokio::time::sleep(Duration::from_secs(5)).await;
    {
        let others: Vec<&Node> = nodes.iter().flatten().collect();
        let elected = wait_until(Duration::from_secs(30), || {
            others.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await;
        assert!(elected, "no new leader after {leader_name} stopped");
    }
    // The bootstrap node has no seeds, as wyse-1 had none.
    let seeds = if leader_index == 0 {
        vec![]
    } else {
        vec![local(ports[0].1)]
    };
    nodes[leader_index] = Some(
        restart_labelled_node(leader_name, leader_port, seeds, &root.child_token(), &[]).await,
    );

    // Every other restart in the lab was back to six within about thirty
    // seconds; give it three times that.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let running = running_web_instances(&live).await;
        if running == 6 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "web ran {running} of six replicas 90 s after {leader_name} restarted: {:?}",
            live_web_per_node(&live).await
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let after = {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        live_web_per_node(&live).await
    };
    let new_leader: Vec<String> = nodes
        .iter()
        .flatten()
        .filter(|n| *n.thinks_leader.borrow())
        .map(|n| n.name.clone())
        .collect();
    eprintln!(
        "#2608: web ran {before:?} before {leader_name} restarted, {after:?} after; leader now {new_leader:?}"
    );

    // Settled, the committed placements name exactly the nodes that run the
    // replicas, and the summary counts what runs.
    let live: Vec<&Node> = nodes.iter().flatten().collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let running = live_web_per_node(&live).await;
        let mut agreed = None;
        for node in &live {
            let Ok(apps) = node.client.desired_apps().await else {
                continue;
            };
            let Some(web) = apps.into_iter().find(|app| app.app == "web") else {
                continue;
            };
            agreed = Some((web.placements == running, web.placements));
            break;
        }
        if let Some((true, _)) = agreed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "placements {agreed:?} never matched what runs: {running:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let summary = live[0].client.cluster_summary().await.unwrap();
    let apps = summary.apps.value.expect("the summary counts apps");
    assert_eq!(apps.running, apps.total, "{apps:?}");
    let instances = summary
        .instances
        .value
        .expect("the summary counts instances");
    assert_eq!((instances.running, instances.desired), (6, 6));

    root.cancel();
    for node in nodes.iter().flatten() {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// Total "scaler" instances across all nodes.
async fn total_scaler_instances(nodes: &[&Node]) -> usize {
    let mut total = 0;
    for node in nodes {
        if let Ok(statuses) = node.client.status().await {
            total += statuses.iter().filter(|s| s.app_name == "scaler").count();
        }
    }
    total
}

/// Start three placement nodes on `base`, `base + 4` and `base + 8`, wait
/// for a leader, and deploy `config` until the single "scaler" replica
/// places.
async fn start_autoscale_cluster(
    base: u16,
    config: &reliaburger::config::Config,
    shutdown: &CancellationToken,
) -> [Node; 3] {
    let n1 = start_node("s1", base, vec![], shutdown).await;
    let n2 = start_node("s2", base + 4, vec![local(base)], shutdown).await;
    let n3 = start_node("s3", base + 8, vec![local(base)], shutdown).await;
    let nodes = [n1, n2, n3];

    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Apply and wait for the single replica to place, re-applying
    // periodically in case a first attempt races leadership under load
    // (the spec is desired state, so re-applying is idempotent).
    let refs = [&nodes[0], &nodes[1], &nodes[2]];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut last_apply: Option<tokio::time::Instant> = None;
    while tokio::time::Instant::now() < deadline {
        if total_scaler_instances(&refs).await >= 1 {
            break;
        }
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let applier = refs
                .iter()
                .find(|n| *n.thinks_leader.borrow())
                .or_else(|| refs.first())
                .expect("at least one node");
            let _ =
                tokio::time::timeout(Duration::from_secs(15), applier.client.apply(config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    nodes
}

/// Wait up to `timeout` for the "scaler" app to reach `want` instances;
/// on failure print every node's autoscale overrides and panic.
async fn assert_scaler_reaches(nodes: &[&Node], want: usize, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if total_scaler_instances(nodes).await >= want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    for n in nodes {
        if let Some(c) = &n.handle.council {
            let ds = c.desired_state().await;
            eprintln!("node {}: overrides={:?}", n.name, ds.autoscale_overrides);
        }
    }
    panic!(
        "autoscaler did not scale up; instances: {}",
        total_scaler_instances(nodes).await
    );
}

/// W8 (L3): a high CPU reading drives the autoscaler to raise the replica
/// override, and the scheduler + reconcilers grow the app to max.
///
/// Feeds the leader's rollup store directly with the series the node
/// collector really records: `process_cpu_percent`, percent of one core,
/// labelled like `mayo::collector` labels it. The app declares no CPU
/// request (ProcessGrill refuses one), so utilisation is measured against a
/// whole core: 90% of a core is well above the 50% target.
/// This test once fed a fake series named `cpu` that nothing in production
/// records, which let it pass while the feature never fired.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn autoscaler_scales_up_on_high_metric() {
    use reliaburger::mayo::rollup::{NodeRollup, RollupAggregate, RollupEntry};

    let shutdown = CancellationToken::new();
    // A 1-replica app that autoscales on cpu, target 50%, max 3.
    let config = reliaburger::config::Config::parse(
        r#"
        [app.scaler]
        script = "exec sleep 600"
        replicas = 1

        [app.scaler.autoscale]
        metric = "cpu"
        target = "50%"
        min = 1
        max = 3
        cooldown = "0s"
    "#,
    )
    .unwrap();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let [n1, n2, n3] = start_autoscale_cluster(base, &config, &shutdown).await;
    let nodes = [&n1, &n2, &n3];

    // The leader's autoscaler reads its own store; feed every node's so it
    // doesn't matter which one leads.
    for node in &nodes {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // The collector labels per-app metrics `namespace/app`, and the
        // autoscaler match is namespace-qualified (M26).
        let mut labels = std::collections::BTreeMap::new();
        labels.insert("app".to_string(), "default/scaler".to_string());
        labels.insert("namespace".to_string(), "default".to_string());
        labels.insert("instance".to_string(), "default__scaler-0".to_string());
        labels.insert("node".to_string(), node.name.clone());
        let rollup = NodeRollup {
            node_id: reliaburger::meat::NodeId::new(&node.name),
            timestamp: now.saturating_sub(30),
            part: 0,
            entries: vec![RollupEntry {
                metric_name: "process_cpu_percent".to_string(),
                labels,
                aggregate: RollupAggregate {
                    min: 90.0,
                    max: 90.0,
                    sum: 90.0,
                    count: 1,
                },
            }],
        };
        let mut w = node.rollup_store.write().await;
        w.ingest(&rollup);
        w.flush().await.unwrap();
    }

    assert_scaler_reaches(&nodes, 3, Duration::from_secs(30)).await;

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// The autoscaler fires from the REAL metrics path, with nothing faked:
/// a ProcessGrill replica busy-loops, each node samples its instances with
/// the same `SystemCollector::collect_agent_instance_metrics` call Bun's
/// collection loop makes, the real rollup worker ships the per-minute
/// aggregates to the leader, and the leader's autoscaler scales the app.
///
/// The only glue the test supplies is the one-second tick that Bun runs in
/// its binary. Rollups cover the previous COMPLETE minute, so the first
/// signal reaches the leader 60–120 s after the burn starts; hence the long
/// timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn autoscaler_scales_up_from_real_collector_cpu() {
    let shutdown = CancellationToken::new();
    // One busy-looping shell burns ~100% of a core; with no CPU request
    // that is ~4x the 25% target, headroom for a loaded CI host.
    let config = reliaburger::config::Config::parse(
        r#"
        [app.scaler]
        script = "while :; do :; done"
        replicas = 1

        [app.scaler.autoscale]
        metric = "cpu"
        target = "25%"
        min = 1
        max = 2
        evaluation_window = "3m"
        cooldown = "0s"
    "#,
    )
    .unwrap();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let [n1, n2, n3] = start_autoscale_cluster(base, &config, &shutdown).await;
    let nodes = [&n1, &n2, &n3];

    for node in &nodes {
        let mayo = node._wired.mayo.clone().expect("placement nodes run Mayo");
        let agent = node._wired.cmd_tx.clone();
        let name = node.name.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let mut collector = reliaburger::mayo::collector::SystemCollector::new();
            let mut cgroups = reliaburger::mayo::job_metrics::CgroupCpu::default();
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {}
                }
                collector.refresh();
                let samples = collector
                    .collect_agent_instance_metrics(&agent, &name, &mut cgroups)
                    .await;
                let mut store = mayo.write().await;
                for sample in &samples {
                    store.insert_now(&sample.key, sample.value);
                }
            }
        });
    }

    // Max is 2 so the test burns at most two cores while it runs.
    assert_scaler_reaches(&nodes, 2, Duration::from_secs(240)).await;

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// W11 (L14): the quorum safety rail rejects a node-level fault that
/// would risk Raft majority. On a 3-member council `max_allowed = 1`, so
/// fully isolating one follower is accepted, but a second partition while
/// that voter is gone from the live view is refused by the quorum rail.
/// Drives the real transport-blocklist path through a council partition;
/// a service-to-service eBPF partition does not affect Raft quorum.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn fault_injection_rejected_when_quorum_at_risk() {
    let auth = NodeFaultAuth::admin("partition-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node_with_auth("r1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "r2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth("r3", base + 8, vec![local(base)], &shutdown, Some(auth)).await;
    let nodes = [&n1, &n2, &n3];

    // Wait for a 3-member council so `council_size == 3`.
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    // Wait until every node has applied the same uniform three-voter
    // config. The self-healing reconciler admits members one action per
    // tick, and each node's quorum rail reads its own Raft metrics: the
    // first partition goes through a follower, which may not have appended
    // the promotion yet and would still count two voters (max allowed 0).
    let grown = wait_until(Duration::from_secs(60), || {
        council_membership_settled(&nodes, 3)
    })
    .await;
    assert!(
        grown,
        "council never settled on a uniform three-voter membership"
    );
    // The rail also subtracts the voters missing from the serving node's
    // API membership table, so wait until every node's table lists all
    // three; otherwise a late join reads as one voter already down.
    assert!(
        wait_until_api_views_list_all(&nodes, Duration::from_secs(30)).await,
        "not every node's API membership listed all three members"
    );

    let leader = nodes
        .iter()
        .find(|n| *n.thinks_leader.borrow())
        .expect("leader exists");

    let mut followers = nodes.iter().filter(|node| node.name != leader.name);
    let isolated = followers.next().expect("leader has a first follower");
    let other = followers.next().expect("leader has a second follower");

    // First node-level fault: cut one follower off from both peers. One
    // unavailable voter is within the quorum budget, so it's accepted.
    partition(isolated, &[leader.name.clone(), other.name.clone()])
        .await
        .expect("first partition should be within the quorum budget");

    // The quorum rail counts voters missing from the leader's live API
    // membership. Until SWIM drops the isolated follower, the only thing
    // refusing a second fault is the single-reservation rule, which would
    // let this test pass without the quorum rail.
    assert!(
        wait_until_api_view_drops(leader, &isolated.name, Duration::from_secs(30)).await,
        "{} never dropped the isolated {} from its API membership",
        leader.name,
        isolated.name
    );

    // Second node-level fault: would take a second voter of the 3-member
    // council out, so the quorum rail must reject it.
    let rejected = partition(leader, std::slice::from_ref(&other.name)).await;
    assert_quorum_refusal(&rejected);

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Assert that a node fault was refused by the quorum rail specifically.
///
/// Other refusals (one node fault already holding the cluster reservation,
/// an unknown leader) would also stop the fault, but they'd pass this test
/// even if the quorum rail were deleted.
fn assert_quorum_refusal<T: std::fmt::Debug>(result: &Result<T, reliaburger::relish::RelishError>) {
    let quorum = matches!(
        result,
        Err(reliaburger::relish::RelishError::ApiError { status: 400, body })
            // Under CI load the leader can briefly suspect a healthy voter too,
            // so it may count one or two affected; either way it's the quorum rail.
            if body.contains("quorum risk: ") && body.contains("council nodes already affected, max allowed is 1")
    );
    assert!(
        quorum,
        "expected the quorum rail's 400 refusal, got {result:?}"
    );
}

/// The council leader's own refusal when a node fault arrives mid membership
/// change (a joint config, or a new config appended since the proposal read it).
const UNSTABLE_COUNCIL_REFUSAL: &str =
    "node fault safety requires a stable current council membership";

/// Whether `error` is exactly the council's pre-reservation refusal for an
/// unsettled membership, either straight from the leader (409) or forwarded
/// by a follower (503 wrapping the leader's 409). The state machine refuses
/// before touching the reservation ledger, so retrying it is safe. Nothing
/// else is retryable here.
fn is_unstable_council_refusal(error: &reliaburger::relish::RelishError) -> bool {
    let reliaburger::relish::RelishError::ApiError { status, body } = error else {
        return false;
    };
    match status {
        409 => body == UNSTABLE_COUNCIL_REFUSAL,
        503 => {
            *body
                == format!(
                    "node fault coordination refused (409 Conflict): {UNSTABLE_COUNCIL_REFUSAL}"
                )
        }
        _ => false,
    }
}

#[test]
fn only_the_exact_unstable_council_refusal_is_retryable() {
    use reliaburger::relish::RelishError;
    let api = |status, body: &str| RelishError::ApiError {
        status,
        body: body.to_string(),
    };
    // The body the 0.1.1 release build saw (run 36679644071).
    assert!(is_unstable_council_refusal(&api(
        503,
        "node fault coordination refused (409 Conflict): node fault safety requires a stable current council membership",
    )));
    assert!(is_unstable_council_refusal(&api(
        409,
        UNSTABLE_COUNCIL_REFUSAL
    )));
    for unrelated in [
        api(409, "node fault would risk council quorum"),
        api(
            503,
            "node fault coordination refused (409 Conflict): node fault would risk council quorum",
        ),
        api(503, "node fault safety requires a known council leader"),
        api(
            503,
            "node fault coordination timed out; ownership remains reserved",
        ),
        api(500, UNSTABLE_COUNCIL_REFUSAL),
        api(
            503,
            "node fault coordination refused (500 Internal Server Error): node fault safety requires a stable current council membership",
        ),
    ] {
        assert!(
            !is_unstable_council_refusal(&unrelated),
            "{unrelated:?} must not be retried"
        );
    }
}

/// Whether every node has applied the same uniform council config of
/// `voters` voters. Counting voters alone isn't enough: openraft's metrics
/// show a membership as soon as it's appended, and a joint config
/// mid-promotion already lists every voter. The leader refuses node faults
/// until that change has settled.
fn council_membership_settled(nodes: &[&Node], voters: usize) -> bool {
    let mut agreed = None;
    for node in nodes {
        let Some(council) = node.handle.council.as_ref() else {
            return false;
        };
        let metrics = council.metrics().borrow().clone();
        let membership = metrics.membership_config.membership();
        let Some(log_id) = *metrics.membership_config.log_id() else {
            return false;
        };
        if membership.get_joint_config().len() != 1
            || membership.voter_ids().count() != voters
            || metrics.last_applied.is_none_or(|applied| applied < log_id)
            || agreed.is_some_and(|agreed| agreed != log_id)
        {
            return false;
        }
        agreed = Some(log_id);
    }
    true
}

/// Inject a node fault, retrying (bounded) only on the leader's exact
/// "stable current council membership" refusal. Any other error is
/// returned to the caller untouched.
async fn inject_node_fault_once_council_settles(
    sender: &Node,
    request: &reliaburger::smoker::types::FaultRequest,
) -> Result<reliaburger::smoker::types::FaultSummary, reliaburger::relish::RelishError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match sender.client.inject_fault(request).await {
            Err(error)
                if is_unstable_council_refusal(&error)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            result => return result,
        }
    }
}

/// Wait until every node's API membership table (what the fault safety
/// rails read) lists every node in `nodes`.
async fn wait_until_api_views_list_all(nodes: &[&Node], timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mut all_listed = true;
        for observer in nodes {
            let table = observer.membership_table.read().await;
            if !nodes
                .iter()
                .all(|node| table.iter().any(|member| member.node_id.0 == node.name))
            {
                all_listed = false;
                break;
            }
        }
        if all_listed {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Wait until `observer`'s API membership table (what the fault safety
/// rails read) no longer lists `target`.
async fn wait_until_api_view_drops(observer: &Node, target: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let listed = observer
            .membership_table
            .read()
            .await
            .iter()
            .any(|member| member.node_id.0 == target);
        if !listed {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// One node's view of another's SWIM state, by name.
fn peer_state(observer: &Node, target: &str) -> Option<reliaburger::mustard::state::NodeState> {
    observer
        .handle
        .membership_rx
        .borrow()
        .iter()
        .find(|m| m.node_id.0 == target)
        .map(|m| m.state)
}

/// #2826: an app pinned to a node that's then cut off may still run there;
/// nobody can see it. The scheduler keeps its placement, since no other node
/// may take it. The summary `relish status` and `agent context` read must
/// call it unknown and name the node it was last on, and `wtf` must say the
/// same, not that it can't be placed.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn an_app_pinned_to_a_partitioned_node_reads_as_unknown_not_unplaceable() {
    use reliaburger::bun::summary::AppState;
    use reliaburger::mustard::state::NodeState;

    let auth = NodeFaultAuth::admin("pinned-partition-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let zone = |zone: &str| NodeSetup {
        labels: std::collections::BTreeMap::from([("zone".to_string(), zone.to_string())]),
        ..NodeSetup::default()
    };
    let n1 = start_node_with("k1", base, vec![], &shutdown, Some(auth.clone()), zone("a")).await;
    let n2 = start_node_with(
        "k2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
        zone("a"),
    )
    .await;
    let n3 = start_node_with(
        "k3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth),
        zone("b"),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let converged = wait_until(Duration::from_secs(30), || {
        nodes.iter().all(|observer| {
            ["k1", "k2", "k3"]
                .iter()
                .all(|name| peer_state(observer, name) == Some(NodeState::Alive))
        }) && council_membership_settled(&nodes, 3)
    })
    .await;
    assert!(
        converged,
        "gossip and the three-voter council never converged"
    );

    let pinned = r#"
        [app.ledger]
        image = "app:v1"
        command = ["sleep", "600"]

        [app.ledger.placement]
        required = ["zone=b"]
    "#;
    let home = apply_until_live(&n1, &nodes, pinned, "ledger").await;
    assert_eq!(home, ["k3"], "ledger is pinned to k3");

    partition(&n3, &["k1".to_string(), "k2".to_string()])
        .await
        .expect("partition injection should succeed");

    // The partition lasts a minute; the summary must say so well inside it.
    let mut last = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    let summary = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the summary never called ledger unknown on k3; last saw {last}"
        );
        if let Ok(summary) = n1.client.cluster_summary().await
            && let Some(apps) = summary.apps.value.as_ref()
        {
            last = format!("{:?}", apps.worst);
            let ledger = apps.worst.iter().find(|app| app.app == "ledger");
            if ledger.is_some_and(|app| {
                app.state == AppState::Unknown
                    && app.unseen.iter().any(|unseen| {
                        unseen.node == "k3"
                            && unseen.replicas == 1
                            && unseen.since_unix_ms.is_some()
                    })
            }) {
                break summary;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let apps = summary.apps.value.as_ref().unwrap();
    assert_eq!(apps.unschedulable, 0, "ledger isn't unplaceable: {apps:?}");
    assert_eq!(apps.down, 0, "ledger isn't down: {apps:?}");

    // The placement stays on k3: nothing moves a pinned app off a lost node.
    let desired = n1.client.desired_apps().await.unwrap();
    let ledger = desired.iter().find(|app| app.app == "ledger").unwrap();
    assert_eq!(
        ledger.placements,
        std::collections::BTreeMap::from([("k3".to_string(), 1)])
    );

    // `relish inspect` doesn't call it unplaced either (#2835).
    let inspection = reliaburger::relish::inspect::collect(&n1.client, "ledger")
        .await
        .expect("inspect collects through k1");
    let rendered = reliaburger::relish::inspect::render(&inspection);
    assert!(!rendered.contains("Unplaced:"), "{rendered}");

    // `wtf` (and so `agent context`) never calls it unplaceable. Here k3's
    // Bun API still answers relish through k1's relay, since the partition
    // cuts gossip and Raft only, so `wtf` may see the replica running and
    // say nothing; if it can't, the finding names k3, not the labels.
    let inputs = reliaburger::relish::wtf::collect(&n1.client, None)
        .await
        .expect("wtf collects through k1");
    let report = reliaburger::relish::wtf::diagnose(&inputs);
    let about_ledger: Vec<_> = report
        .warnings
        .iter()
        .chain(&report.critical)
        .filter(|finding| finding.affected_resource == "app.ledger/default")
        .collect();
    for finding in &about_ledger {
        assert_eq!(finding.id, "replicas-unknown", "{about_ledger:?}");
        assert!(
            finding
                .title
                .starts_with("app ledger: 1 replica on k3, state unknown since "),
            "{}",
            finding.title
        );
    }

    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// #2867: once the scheduler records the app pinned to a cut-off node as
/// short, because it can't move it, the readers that read that record agree
/// with the summary: `relish apps ledger`, `relish agent explain --placement
/// ledger` and the timeline's scheduler event all say `ledger` is unknown on
/// k3, with "can't move it elsewhere" as the detail, not that it's
/// unschedulable.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn every_reader_calls_an_app_pinned_to_a_partitioned_node_unknown() {
    use reliaburger::mustard::state::NodeState;
    use reliaburger::relish::agent::{timeline, why};

    let auth = NodeFaultAuth::admin("pinned-readers-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let zone = |zone: &str| NodeSetup {
        labels: std::collections::BTreeMap::from([("zone".to_string(), zone.to_string())]),
        ..NodeSetup::default()
    };
    let n1 = start_node_with("r1", base, vec![], &shutdown, Some(auth.clone()), zone("a")).await;
    let n2 = start_node_with(
        "r2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
        zone("a"),
    )
    .await;
    let n3 = start_node_with(
        "r3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth),
        zone("b"),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let converged = wait_until(Duration::from_secs(30), || {
        nodes.iter().all(|observer| {
            ["r1", "r2", "r3"]
                .iter()
                .all(|name| peer_state(observer, name) == Some(NodeState::Alive))
        }) && council_membership_settled(&nodes, 3)
    })
    .await;
    assert!(
        converged,
        "gossip and the three-voter council never converged"
    );

    let pinned = r#"
        [app.ledger]
        image = "app:v1"
        command = ["sleep", "600"]

        [app.ledger.placement]
        required = ["zone=b"]
    "#;
    let home = apply_until_live(&n1, &nodes, pinned, "ledger").await;
    assert_eq!(home, ["r3"], "ledger is pinned to r3");

    partition(&n3, &["r1".to_string(), "r2".to_string()])
        .await
        .expect("partition injection should succeed");

    // The partition lasts a minute. Inside it, the scheduler records ledger
    // as short, keeps it on r3, and every reader must call it unknown there.
    let scope = timeline::Scope {
        window: timeline::Window {
            since: 0,
            until: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3_600,
        },
        app: Some("ledger"),
        namespace: Some("default"),
        limit: usize::MAX,
    };
    let question = why::Question::placement("ledger", "default").unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(50);
    let mut last = String::new();
    let (apps_text, placement, event) = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the readers never agreed ledger is unknown on r3; last saw {last}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Ok(desired) = n1.client.desired_apps().await else {
            continue;
        };
        let Some(ledger) = desired.iter().find(|app| app.app == "ledger") else {
            continue;
        };
        if ledger.unschedulable.is_none() {
            last = format!("ledger not yet short: {ledger:?}");
            continue;
        }
        let Ok(instances) = reliaburger::relish::apps_cmd::collect_instances(&n1.client).await
        else {
            continue;
        };
        if !instances.unreachable.contains_key("r3") {
            last = format!("r3 not yet unreachable: {:?}", instances.unreachable);
            continue;
        }
        let rows: Vec<_> = instances
            .rows
            .iter()
            .filter(|row| row.instance.app_name == "ledger")
            .cloned()
            .collect();
        let apps_text =
            reliaburger::relish::apps_cmd::render_instances(&rows, &desired, &instances);
        let inputs = timeline::collect(&n1.client, &scope).await;
        let events = timeline::timeline(inputs, &scope).data.entries;
        let event = events.into_iter().find(|entry| {
            entry.rule.as_deref() == Some("placement.short")
                && entry.details.get("unreachable").map(String::as_str) == Some("r3")
        });
        let Some(event) = event else {
            last = format!("no unknown placement event yet; apps said {apps_text}");
            continue;
        };
        let inputs = timeline::collect(&n1.client, &scope).await;
        let answer = why::placement(
            &question,
            Ok(&desired[..]),
            &instances.unreachable,
            inputs,
            None,
        )
        .expect("explain --placement answers");
        let placement = answer.data.placement.expect("an app placement");
        break (apps_text, placement, event);
    };

    // `relish apps ledger`.
    assert!(
        apps_text.contains("ledger (namespace default) is unknown: 1 replica on r3, state unknown"),
        "{apps_text}"
    );
    assert!(
        apps_text.contains("can't move it elsewhere: no ready node has its required labels"),
        "{apps_text}"
    );
    assert!(!apps_text.contains("unschedulable"), "{apps_text}");

    // `relish agent explain --placement ledger`.
    assert_eq!(placement.unplaced_reason, None, "{placement:?}");
    let unknown = placement.unknown.as_deref().unwrap_or_default();
    assert!(
        unknown.starts_with("1 replica on r3, state unknown since "),
        "{placement:?}"
    );
    assert_eq!(
        placement.cannot_move_reason.as_deref(),
        Some("no_label_match")
    );

    // The timeline's scheduler event.
    let message = event.message.lines().join(" ");
    assert!(
        message.contains("default/ledger is unknown: 1 replica on r3"),
        "{message}"
    );
    assert!(
        message.contains("can't move it elsewhere: no ready node has its required labels"),
        "{message}"
    );

    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// Whether the leader of `nodes` hears a report that `reporter` sent after
/// `since`, in time. Gossip and Raft coming back don't say that it reports.
async fn leader_hears_from(nodes: &[&Node], reporter: &str, since: tokio::time::Instant) -> bool {
    let stale_after = Duration::from_secs(NodeSetup::default().stale_report_timeout_secs);
    let reporter = reliaburger::meat::NodeId::new(reporter);
    // These nodes report every second. The rest is the sender's reconnect
    // backoff and a busy host.
    wait_until(Duration::from_secs(15), || {
        nodes
            .iter()
            .filter(|node| *node.thinks_leader.borrow())
            .any(|leader| {
                let reports = leader._wired.aggregated_rx.borrow();
                reports
                    .receive_deadlines
                    .get(&reporter)
                    .is_some_and(|deadline| *deadline > since + stale_after)
            })
    })
    .await
}

/// W11 (L15): a chaos partition populates the real gossip + Raft
/// transport blocklists, so the isolated node stops answering SWIM
/// probes and its peers mark it Dead. Healing clears the blocklists and
/// the node rejoins. This drives the binary path: a council partition fault
/// on the isolated node, membership observed through the peers' watch.
///
/// The partition must hold in both directions on Raft as well (#1810). The
/// blocklists only stopped the isolated node's own RPCs, so the leader's
/// AppendEntries still reached it and it kept applying the log. A write
/// made on the leader during the partition must not reach q3 until the heal.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn partition_isolates_a_node_for_real() {
    use reliaburger::mustard::state::NodeState;

    let auth = NodeFaultAuth::admin("partition-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node_with_auth("q1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "q2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth("q3", base + 8, vec![local(base)], &shutdown, Some(auth)).await;
    let nodes = [&n1, &n2, &n3];

    // Gossip can converge before Raft has elected a stable three-voter council.
    // The reservation endpoint correctly refuses during that bootstrap window.
    let converged = wait_until(Duration::from_secs(30), || {
        nodes.iter().all(|obs| {
            ["q1", "q2", "q3"]
                .iter()
                .all(|t| peer_state(obs, t) == Some(NodeState::Alive))
                && obs.handle.council.as_ref().is_some_and(|council| {
                    let metrics = council.metrics().borrow().clone();
                    metrics.current_leader.is_some()
                        && metrics.membership_config.membership().voter_ids().count() == 3
                        && metrics
                            .membership_config
                            .membership()
                            .get_joint_config()
                            .len()
                            == 1
                })
        })
    })
    .await;
    assert!(
        converged,
        "gossip and the three-voter council never fully converged"
    );

    // Cut q3 off from q1 and q2. The partition is injected ON q3, whose
    // agent holds the real blocklist handles; the transport drops traffic
    // both to and from the blocked peers, so detection is symmetric.
    let fault = partition(&n3, &["q1".to_string(), "q2".to_string()])
        .await
        .expect("partition injection should succeed");

    // q1 must stop seeing q3 as Alive within the SWIM failure-detection
    // window. The membership snapshot drops down nodes, so a confirmed-Dead
    // q3 disappears from the view entirely (`None`) — either way it is no
    // longer a live peer.
    let detected = wait_until(Duration::from_secs(30), || {
        peer_state(&n1, "q3") != Some(NodeState::Alive)
    })
    .await;
    assert!(
        detected,
        "q1 never dropped the partitioned q3 from its live view; saw {:?}",
        peer_state(&n1, "q3")
    );

    // A write on the leader, which q1 and q2 elect between them if q3 led.
    let marker = reliaburger::sesame::token::create_token(
        "written-during-partition",
        reliaburger::sesame::types::ApiRole::ReadOnly,
        reliaburger::sesame::types::TokenScope::default(),
        None,
    )
    .unwrap()
    .token;
    let holds_marker = |node: &Node| {
        let council = node.handle.council.clone();
        async move {
            let council = council.expect("every test node holds a council seat");
            council
                .api_tokens()
                .await
                .iter()
                .any(|token| token.name == "written-during-partition")
        }
    };
    let mut written = false;
    for _ in 0..60 {
        for node in [&n1, &n2] {
            let council = node.handle.council.as_ref().expect("council seat");
            if !written
                && council
                    .write(reliaburger::council::types::RaftRequest::CreateApiToken(
                        marker.clone(),
                    ))
                    .await
                    .is_ok()
            {
                written = true;
            }
        }
        if written {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        written,
        "neither q1 nor q2 accepted a write during the partition"
    );
    for _ in 0..40 {
        if holds_marker(&n1).await && holds_marker(&n2).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(holds_marker(&n1).await && holds_marker(&n2).await);
    // Five seconds is many heartbeats: a leader still reaching q3 would have
    // replicated the entry long before.
    for _ in 0..50 {
        assert!(
            !holds_marker(&n3).await,
            "the partitioned q3 applied a write made on the leader during its partition"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Hold the partition until q3 no longer lists its blocked peers either.
    // A heal that looked those peers up in q3's live membership then found
    // nobody to unblock, so q3 stayed cut off and the cluster never released
    // the fault's reservation (#1820, #1835). Healing as soon as q1 noticed
    // only hit that when a loaded host made detection slow.
    let isolated = wait_until(Duration::from_secs(60), || {
        ["q1", "q2"]
            .iter()
            .all(|peer| peer_state(&n3, peer).is_none())
    })
    .await;
    assert!(
        isolated,
        "q3 still lists its blocked peers; saw q1 {:?}, q2 {:?}",
        peer_state(&n3, "q1"),
        peer_state(&n3, "q2")
    );

    // Heal: clear q3's blocklists and it should rejoin and be Alive again.
    n3.client
        .clear_fault(fault.id, Some("q3"), true)
        .await
        .expect("heal should succeed");

    let mut caught_up = false;
    for _ in 0..300 {
        if holds_marker(&n3).await {
            caught_up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(caught_up, "q3 never applied the write after the heal");

    let recovered = wait_until(Duration::from_secs(30), || {
        peer_state(&n1, "q3") == Some(NodeState::Alive)
    })
    .await;
    assert!(
        recovered,
        "q3 never recovered to Alive after healing; saw {:?}",
        peer_state(&n1, "q3")
    );
    // Only that reports still arrive. This fault cuts gossip and Raft, never
    // the reporting link, so it can't tell whether a lost report is sent
    // again: `authenticated_node_kill_fails_and_restores_a_real_cluster_member`
    // and the report worker's own tests do.
    assert!(
        leader_hears_from(&nodes, "q3", tokio::time::Instant::now()).await,
        "the leader heard no new report from q3 after the heal"
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Phase 15 M8: an authenticated node-kill request reaches the named node,
/// closes all three cluster transports, becomes externally observable as
/// node failure, and is manually reversible through that node's still-live
/// management API.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node node-failure acceptance; run with make test-cluster"]
async fn authenticated_node_kill_fails_and_restores_a_real_cluster_member() {
    use reliaburger::mustard::state::NodeState;
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let auth = NodeFaultAuth::admin("chaos-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node_with_auth("f1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "f2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth("f3", base + 8, vec![local(base)], &shutdown, Some(auth)).await;
    let nodes = [&n1, &n2, &n3];

    let converged = wait_until(Duration::from_secs(30), || {
        nodes.iter().all(|observer| {
            ["f1", "f2", "f3"]
                .iter()
                .all(|target| peer_state(observer, target) == Some(NodeState::Alive))
        })
    })
    .await;
    assert!(converged, "cluster never fully converged to Alive");
    let voters_ready = wait_until(Duration::from_secs(60), || {
        council_membership_settled(&nodes, 3)
    })
    .await;
    assert!(
        voters_ready,
        "council never settled on a uniform three-voter membership"
    );

    let source = nodes
        .iter()
        .find(|node| *node.thinks_leader.borrow())
        .copied()
        .expect("leader exists");
    let target = nodes
        .iter()
        .find(|node| node.name != source.name)
        .copied()
        .expect("follower exists");
    let request = FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::NodeKill {
            kill_containers: false,
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some(target.name.clone()),
        duration: Duration::from_secs(60),
        injected_by: "untrusted-body".to_string(),
        reason: Some("node failure acceptance".to_string()),
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };
    // The self-healing loop may still change membership between our check and
    // the leader's own proposal; the leader then refuses before reserving
    // anything. Retry exactly that refusal and nothing else.
    let summary = inject_node_fault_once_council_settles(source, &request)
        .await
        .expect("authorised node fault should reach its target");

    let failed = wait_until(Duration::from_secs(30), || {
        nodes
            .iter()
            .filter(|observer| observer.name != target.name)
            .all(|observer| peer_state(observer, &target.name) != Some(NodeState::Alive))
    })
    .await;
    assert!(
        failed,
        "{} still sees {} Alive after node kill",
        source.name, target.name
    );

    let other = nodes
        .iter()
        .find(|node| node.name != source.name && node.name != target.name)
        .copied()
        .expect("second follower exists");
    assert!(
        wait_until_api_view_drops(other, &target.name, Duration::from_secs(30)).await,
        "{} never dropped the killed {} from its API membership",
        other.name,
        target.name
    );
    let mut unsafe_second_kill = request.clone();
    unsafe_second_kill.target_node = Some(other.name.clone());
    let refused = other.client.inject_fault(&unsafe_second_kill).await;
    assert_quorum_refusal(&refused);
    assert!(
        other.client.list_faults().await.unwrap().is_empty(),
        "a refused second voter fault must leave no active effect"
    );
    assert!(
        source.client.list_faults().await.unwrap().is_empty(),
        "a refused second voter fault must not mutate the routing node"
    );

    target
        .client
        .clear_fault(summary.id, Some(&target.name), true)
        .await
        .expect("authorised manual reversal should reopen target transports");
    let recovered = wait_until(Duration::from_secs(30), || {
        peer_state(source, &target.name) == Some(NodeState::Alive)
    })
    .await;
    assert!(
        recovered,
        "{} did not rejoin after node fault reversal",
        target.name
    );
    // The kill closed the reporting link too, unlike a partition, and the
    // leader is the one the node reported to before.
    assert!(
        leader_hears_from(&nodes, &target.name, tokio::time::Instant::now()).await,
        "the leader heard no new report from {} after the reversal",
        target.name
    );

    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// #2809: when a node dies, the app pinned to it also reports
/// `replicas-unknown` (#2826), `unschedulable` or `under-replicated`, and
/// `no-backends`, beside the node's `node-dead`.
/// `relish wtf` relates them: the node's finding names the app it strands,
/// ranks above every finding it causes, and each of the app's findings
/// names the node as its cause.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node node-failure acceptance; run with make test-cluster"]
async fn wtf_names_a_dead_node_as_the_cause_of_its_pinned_apps_findings() {
    use reliaburger::mustard::state::NodeState;
    use reliaburger::relish::wtf;
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let auth = NodeFaultAuth::admin("cause-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let setup = |zone: &str| NodeSetup {
        labels: [("zone".to_string(), zone.to_string())].into(),
        // The leader gives up the dead node's placement soon, so the
        // scheduler records the pinned app as unschedulable.
        stale_node_grace: Some(Duration::from_secs(5)),
        ..NodeSetup::default()
    };
    let n1 = start_node_with(
        "c1",
        base,
        vec![],
        &shutdown,
        Some(auth.clone()),
        setup("a"),
    )
    .await;
    let n2 = start_node_with(
        "c2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
        setup("a"),
    )
    .await;
    let n3 = start_node_with(
        "c3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth),
        setup("c"),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let converged = wait_until(Duration::from_secs(30), || {
        nodes.iter().all(|observer| {
            ["c1", "c2", "c3"]
                .iter()
                .all(|target| peer_state(observer, target) == Some(NodeState::Alive))
        })
    })
    .await;
    assert!(converged, "cluster never fully converged to Alive");
    let voters_ready = wait_until(Duration::from_secs(60), || {
        council_membership_settled(&nodes, 3)
    })
    .await;
    assert!(voters_ready, "council never settled on three voters");

    // Pinned to zone c: only c3 can run it.
    let pinned = r#"
        [app.api]
        image = "app:v1"
        command = ["sleep", "600"]

        [app.api.placement]
        required = ["zone=c"]
    "#;
    assert_eq!(apply_until_live(&n1, &nodes, pinned, "api").await, ["c3"]);

    // c3 dies: its cluster transports close and its containers go.
    let request = FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::NodeKill {
            kill_containers: true,
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some("c3".to_string()),
        // Long enough that the fault outlasts every wait below under load.
        duration: Duration::from_secs(600),
        injected_by: String::new(),
        reason: Some("#2809 acceptance".to_string()),
        include_leader: true,
        override_safety: false,
        acknowledged: true,
    };
    // c1 survives, so it sends the fault and asks wtf afterwards.
    let observer = &n1;
    inject_node_fault_once_council_settles(observer, &request)
        .await
        .expect("the node fault reaches c3");
    let failed = wait_until(Duration::from_secs(30), || {
        peer_state(&n1, "c3") != Some(NodeState::Alive)
            && peer_state(&n2, "c3") != Some(NodeState::Alive)
    })
    .await;
    assert!(failed, "c1 and c2 still see c3 alive");

    // #2862: c3's own Bun still runs. It sees the killed container exit and
    // restarts it, and wtf can still reach c3 directly. Wait until the
    // observer calls c3 dead and c3 reports api running again: that is
    // the state load used to reach before wtf's first look, and the
    // replica there mustn't count.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        // The live membership view drops a dead member; the API's node
        // list, which wtf reads, still calls it dead.
        let state = peer_state(observer, "c3");
        let dead = matches!(state, Some(NodeState::Dead) | None);
        let restarted = tokio::time::timeout(Duration::from_secs(5), n3.client.status())
            .await
            .ok()
            .and_then(Result::ok)
            .is_some_and(|statuses| {
                statuses
                    .iter()
                    .any(|status| status.app_name == "api" && status.is_ready())
            });
        if dead && restarted {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "c3 never went dead with api restarted on it (state: {state:?}, restarted: {restarted})"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Ask wtf until the app's findings are tied to the node.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let report = loop {
        let latest = match wtf::collect(&observer.client, None).await {
            Ok(inputs) => Some(wtf::diagnose(&inputs)),
            Err(_) => None,
        };
        let related = latest.as_ref().is_some_and(|report| {
            report.critical.iter().any(|finding| {
                finding.id == "node-dead"
                    && finding.affected_resource == "node.c3"
                    && finding.strands == ["app.api/default"]
            })
        });
        if related {
            break latest.unwrap();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "wtf never named c3 as the cause of api's findings: {latest:#?}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    };

    let findings: Vec<&wtf::WtfFinding> = report.critical.iter().chain(&report.warnings).collect();
    let app_findings: Vec<&&wtf::WtfFinding> = findings
        .iter()
        .filter(|finding| finding.affected_resource == "app.api/default")
        .collect();
    assert!(!app_findings.is_empty(), "{report:#?}");
    for finding in &app_findings {
        let Some(cause) = finding.cause.as_ref() else {
            panic!("{} on api names no cause: {report:#?}", finding.id);
        };
        assert_eq!(cause.id, "node-dead");
        assert_eq!(cause.affected_resource, "node.c3");
        if finding.id == "unschedulable" {
            assert_eq!(cause.relation, wtf::CauseRelation::Pinned, "{report:#?}");
        }
    }
    let node_dead = report
        .critical
        .iter()
        .position(|finding| finding.id == "node-dead")
        .unwrap();
    for (index, finding) in report.critical.iter().enumerate() {
        if finding.cause.is_some() {
            assert!(
                index > node_dead,
                "{} ranks above its cause: {report:#?}",
                finding.id
            );
        }
    }

    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// The `web` the spread cluster runs: a host app on `port`, so placement
/// puts exactly one replica on each node (#2611). The port comes from
/// [`cluster_support::listening_port`], one of the test's own (#3078).
fn spread_web(port: u16) -> String {
    format!(
        r#"
    [app.web]
    script = "while true; do echo tick from $$; sleep 0.3; done"
    port = {port}
    replicas = 3
"#
    )
}

/// The same `web` with no port, for the tests that lose a node and expect
/// its replica on a survivor: a host app with no port can run two replicas
/// on one node, one with a port can't (#2611).
const SPREAD_WEB_WITHOUT_PORT: &str = r#"
    [app.web]
    script = "while true; do echo tick from $$; sleep 0.3; done"
    replicas = 3
"#;

/// Start three authenticated nodes and wait until a 3-replica `web` runs one
/// replica on each. Used by the tests that act on a replica somewhere else.
/// Each node gets a child of `shutdown`, so a test can stop one node alone.
async fn start_spread_web_cluster(
    prefix: &str,
    first_port: u16,
    shutdown: &CancellationToken,
) -> [Node; 3] {
    let port = cluster_support::listening_port();
    start_spread_cluster_running(prefix, first_port, shutdown, &spread_web(port)).await
}

/// [`start_spread_web_cluster`], running `web` as `config` declares it.
async fn start_spread_cluster_running(
    prefix: &str,
    first_port: u16,
    shutdown: &CancellationToken,
    config: &str,
) -> [Node; 3] {
    let auth = NodeFaultAuth::admin(&format!("{prefix}-admin"));
    let n1 = start_node_with_auth(
        &format!("{prefix}1"),
        first_port,
        vec![],
        &shutdown.child_token(),
        Some(auth.clone()),
    )
    .await;
    let n2 = start_node_with_auth(
        &format!("{prefix}2"),
        first_port + 4,
        vec![local(first_port)],
        &shutdown.child_token(),
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth(
        &format!("{prefix}3"),
        first_port + 8,
        vec![local(first_port)],
        &shutdown.child_token(),
        Some(auth),
    )
    .await;
    {
        let nodes = [&n1, &n2, &n3];
        let ready = wait_until(Duration::from_secs(30), || {
            nodes.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await;
        assert!(ready, "no leader elected");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let config = reliaburger::config::Config::parse(config).unwrap();
        assert_listening_on_app_ports(&config);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut last_apply: Option<tokio::time::Instant> = None;
        loop {
            // Wait for a running replica with a pid on every node, not just a
            // live status: callers read `web_process` straight away, and a
            // replica can be live (say, `starting`) before it runs (#1961).
            if live_web_instances(&nodes).await == 3
                && nodes_running_web(&nodes).await == 3
                && every_node_runs_a_web_process(&nodes).await
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "web never spread one running replica per node"
            );
            if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
                let _ =
                    tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config)).await;
                last_apply = Some(tokio::time::Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    [n1, n2, n3]
}

/// The ordinal of every live `web` instance on `nodes`, by node, read from
/// its id, lowest first.
async fn web_ordinals(nodes: &[&Node]) -> Vec<(u32, String)> {
    let mut ordinals: Vec<(u32, String)> = web_instance_ids(nodes)
        .await
        .into_iter()
        .map(|placed| {
            let (node, id) = placed.split_once('/').unwrap();
            let identity = reliaburger::grill::InstanceIdentity::parse(id)
                .unwrap_or_else(|| panic!("{id} is not a canonical instance id"));
            (identity.ordinal, node.to_string())
        })
        .collect();
    ordinals.sort();
    ordinals
}

/// Z6.7, #346: losing the leader node of three must bring the app back to
/// three replicas on the survivors without touching either survivor's
/// replica, spread so neither runs all three, and without churning
/// generations of replacements or leaving stopped instances behind.
/// `relish wtf` flags the gap while it lasts.
///
/// #398: the three replicas are `web-0`, `web-1` and `web-2`, one per node,
/// not `web-0` three times; the replacement takes the ordinal the lost node's
/// replica had, and the survivors keep theirs.
///
/// Its `web` has no `port`: two survivors can run three replicas of a host
/// app only when it doesn't listen on a port of the node's (#2611).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn losing_the_leader_node_places_only_its_replica_on_the_survivors() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let nodes = start_spread_cluster_running("nl", base, &shutdown, SPREAD_WEB_WITHOUT_PORT).await;
    let spread = web_ordinals(&nodes.iter().collect::<Vec<_>>()).await;
    let numbers: Vec<u32> = spread.iter().map(|(ordinal, _)| *ordinal).collect();
    assert_eq!(numbers, [0, 1, 2], "replicas share an id: {spread:?}");
    let entry = &nodes[0];
    // Lose the leader when it isn't the entry node, as the tour's node-3 was;
    // otherwise any other node, so the test never loses its own client.
    let doomed = nodes[1..]
        .iter()
        .find(|node| *node.thinks_leader.borrow())
        .unwrap_or(&nodes[2]);
    let survivors: Vec<&Node> = nodes
        .iter()
        .filter(|node| node.name != doomed.name)
        .collect();
    let mut before = std::collections::HashMap::new();
    for node in &survivors {
        before.insert(node.name.clone(), web_process(node).await.unwrap().0);
    }
    let lost_ordinal = spread
        .iter()
        .find(|(_, node)| *node == doomed.name)
        .map(|(ordinal, _)| *ordinal)
        .expect("the doomed node ran a replica");

    doomed._wired.shutdown.cancel();

    // wtf sees the gap before the scheduler has closed it.
    let flagged = async {
        loop {
            if let Ok(inputs) = reliaburger::relish::wtf::collect(&entry.client, None).await {
                let report = reliaburger::relish::wtf::diagnose(&inputs);
                if report
                    .warnings
                    .iter()
                    .any(|finding| finding.id == "under-replicated")
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    assert!(
        tokio::time::timeout(Duration::from_secs(30), flagged)
            .await
            .is_ok(),
        "wtf never noticed that web ran fewer replicas than it wanted"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    while live_web_instances(&survivors).await < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "web never got back to three replicas on the survivors"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Hold still: no more replacements start once three run.
    let settled = std::collections::BTreeSet::from_iter(web_instance_ids(&survivors).await);
    tokio::time::sleep(Duration::from_secs(15)).await;
    let later = std::collections::BTreeSet::from_iter(web_instance_ids(&survivors).await);
    assert!(
        later.is_subset(&settled),
        "new replicas kept starting after three ran: {settled:?} then {later:?}"
    );
    assert_eq!(live_web_instances(&survivors).await, 3);
    // The survivors kept their ordinals and the replacement took the lost one.
    let healed = web_ordinals(&survivors).await;
    let kept: Vec<_> = spread
        .iter()
        .filter(|(_, node)| *node != doomed.name)
        .collect();
    for survivor in &kept {
        assert!(healed.contains(survivor), "{survivor:?} moved: {healed:?}");
    }
    let replacement: Vec<_> = healed.iter().filter(|o| !kept.contains(o)).collect();
    assert_eq!(
        replacement.len(),
        1,
        "expected one replacement: {spread:?} then {healed:?}"
    );
    assert_eq!(
        replacement[0].0, lost_ordinal,
        "the replacement didn't take the lost ordinal: {spread:?} then {healed:?}"
    );
    // Every survivor still runs its own replica, untouched: only the
    // missing replica was placed, beside them (#346).
    for node in &survivors {
        let running: Vec<u32> = node
            .client
            .status()
            .await
            .unwrap()
            .into_iter()
            .filter(|status| status.app_name == "web" && status.is_ready())
            .filter_map(|status| status.pid)
            .collect();
        assert!(
            running.contains(&before[&node.name]),
            "{}'s replica was replaced: it ran pid {} and now runs {running:?}",
            node.name,
            before[&node.name]
        );
        assert!(
            running.len() <= 2,
            "{} runs {} of three replicas",
            node.name,
            running.len()
        );
    }
    // Nothing was stopped, so nothing stopped is left behind.
    let mut leftovers = Vec::new();
    for node in &survivors {
        for status in node.client.status().await.unwrap() {
            if status.app_name == "web" && !status.is_ready() {
                leftovers.push(format!("{}/{} {}", node.name, status.id, status.state));
            }
        }
    }
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let report = reliaburger::relish::wtf::diagnose(
        &reliaburger::relish::wtf::collect(&entry.client, None)
            .await
            .unwrap(),
    );
    assert!(
        !report
            .warnings
            .iter()
            .any(|finding| finding.id == "under-replicated"),
        "{:?}",
        report.warnings
    );
    shutdown.cancel();
}

/// V02 chaos C2: a node-kill fault on a worker (not the leader) that also
/// kills its containers must bring the app back to three running replicas on
/// the two survivors. The killed node's API stays open, so whatever it
/// reports is observed but not counted: only the survivors carry the load.
///
/// Then the case heals the node the way `relish test` from a laptop does:
/// through another node, after gossip has declared the target dead and
/// stopped publishing it. The clear must still reach the target, and the
/// target must rejoin, instead of staying dead until the fault expires.
///
/// Its `web` has no `port`: two survivors can run three replicas of a host
/// app only when it doesn't listen on a port of the node's (#2611).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_killed_worker_has_its_replica_rescheduled_on_the_survivors() {
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let nodes = start_spread_cluster_running("kw", base, &shutdown, SPREAD_WEB_WITHOUT_PORT).await;
    // The quorum rail admits one affected voter only once three vote, and the
    // leader refuses node faults until that membership has settled.
    let council: Vec<&Node> = nodes.iter().collect();
    let voters_ready = wait_until(Duration::from_secs(60), || {
        council_membership_settled(&council, 3)
    })
    .await;
    assert!(
        voters_ready,
        "council never settled on a uniform three-voter membership"
    );
    let leader = nodes
        .iter()
        .find(|node| *node.thinks_leader.borrow())
        .expect("a leader exists");
    let entry = &nodes[0];
    let target = nodes
        .iter()
        .find(|node| node.name != leader.name && node.name != entry.name)
        .or_else(|| nodes.iter().find(|node| node.name != leader.name))
        .expect("a worker exists");
    let survivors: Vec<&Node> = nodes
        .iter()
        .filter(|node| node.name != target.name)
        .collect();

    let summary = inject_node_fault_once_council_settles(
        entry,
        &FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type: FaultType::NodeKill {
                kill_containers: true,
            },
            target_service: String::new(),
            namespace: None,
            target_instance: None,
            target_node: Some(target.name.clone()),
            duration: Duration::from_secs(300),
            injected_by: String::new(),
            reason: Some("chaos C2 worker failure".to_string()),
            include_leader: false,
            override_safety: false,
            acknowledged: true,
        },
    )
    .await
    .expect("a worker node kill is admitted");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let running = running_web_instances(&survivors).await;
        if running >= 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "web never got back to three running replicas on the survivors \
             after {} was killed; survivors run {running}, the killed node reports {:?}",
            target.name,
            target.client.status().await.map(|statuses| statuses
                .into_iter()
                .filter(|s| s.app_name == "web")
                .map(|s| s.state)
                .collect::<Vec<_>>())
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let router = survivors[0];
    let declared_dead = wait_until(Duration::from_secs(60), || {
        peer_state(router, &target.name).is_none()
    })
    .await;
    assert!(
        declared_dead,
        "{} still publishes {} as {:?}",
        router.name,
        target.name,
        peer_state(router, &target.name)
    );
    router
        .client
        .clear_fault(summary.id, Some(&target.name), false)
        .await
        .expect("the clear reaches a node gossip has declared dead");
    let rejoined = wait_until(Duration::from_secs(30), || {
        survivors.iter().all(|observer| {
            peer_state(observer, &target.name)
                == Some(reliaburger::mustard::state::NodeState::Alive)
        })
    })
    .await;
    assert!(rejoined, "{} did not rejoin after its clear", target.name);
    shutdown.cancel();
}

/// The number of `web` instances in the `running` state on `nodes`.
async fn running_web_instances(nodes: &[&Node]) -> usize {
    let mut count = 0;
    for node in nodes {
        if let Ok(statuses) = node.client.status().await {
            count += statuses
                .iter()
                .filter(|s| s.app_name == "web" && s.is_ready())
                .count();
        }
    }
    count
}

/// The ids of every live `web` instance on `nodes`.
async fn web_instance_ids(nodes: &[&Node]) -> Vec<String> {
    let mut ids = Vec::new();
    for node in nodes {
        if let Ok(statuses) = node.client.status().await {
            ids.extend(
                statuses
                    .into_iter()
                    .filter(|s| {
                        s.app_name == "web"
                            && !matches!(s.state.as_str(), "stopped" | "stopping" | "failed")
                    })
                    .map(|s| format!("{}/{}", node.name, s.id)),
            );
        }
    }
    ids
}

/// The pid and restart count of `node`'s `web` replica.
async fn web_process(node: &Node) -> Option<(u32, u32)> {
    node.client
        .status()
        .await
        .ok()?
        .into_iter()
        .find(|status| status.app_name == "web" && status.is_ready())
        .and_then(|status| Some((status.pid?, status.restart_count)))
}

/// Whether every node in `nodes` has a running `web` replica with a pid.
async fn every_node_runs_a_web_process(nodes: &[&Node]) -> bool {
    for node in nodes {
        if web_process(node).await.is_none() {
            return false;
        }
    }
    true
}

/// Z2.1: a workload fault sent to one node kills the replica that runs on
/// another. The laptop only talks to node 1, so `relish fault kill` has to
/// reach wherever the replica lives, and the replica rail has to count the
/// replicas on every node rather than node 1's share.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_kill_sent_to_one_node_kills_a_replica_on_another() {
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let nodes = start_spread_web_cluster("wk", base, &shutdown).await;
    let [entry, target, bystander] = &nodes;

    let (target_pid, _) = web_process(target).await.expect("target runs web");
    let (bystander_pid, _) = web_process(bystander).await.expect("bystander runs web");

    let kill = |count, node: Option<&str>| FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::Kill { count },
        target_service: "web".to_string(),
        namespace: None,
        target_instance: None,
        target_node: node.map(str::to_string),
        duration: Duration::from_secs(0),
        injected_by: String::new(),
        reason: Some("cross-node workload fault".to_string()),
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };

    // Killing every replica is refused, even though the entry node holds
    // only one of them.
    let refused = entry.client.inject_fault(&kill(3, None)).await;
    assert!(
        matches!(&refused, Err(reliaburger::relish::RelishError::ApiError { status: 400, body })
            if body.contains("replica")),
        "expected the replica rail to refuse, got {refused:?}"
    );

    let summary = entry
        .client
        .inject_fault(&kill(1, Some(&target.name)))
        .await
        .expect("the entry node should route the kill to the owner");
    assert_eq!(summary.node.as_deref(), Some(target.name.as_str()));

    let restarted = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some((pid, restarts)) = web_process(target).await
                && pid != target_pid
                && restarts > 0
            {
                break true;
            }
            if tokio::time::Instant::now() >= deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    assert!(
        restarted,
        "{}'s web replica was not killed and restarted",
        target.name
    );
    assert_eq!(
        web_process(bystander).await.map(|(pid, _)| pid),
        Some(bystander_pid),
        "a replica on an untargeted node must not be touched"
    );

    // The routed fault is listed with its owner, cluster-wide.
    let listing = entry.client.list_cluster_faults().await.unwrap();
    assert!(
        listing
            .faults
            .iter()
            .all(|fault| fault.node.as_deref() == Some(target.name.as_str())),
        "{:?}",
        listing.faults
    );

    shutdown.cancel();
    for node in &nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// Z6.1: a network fault acts where a connection starts, so a DNS fault on
/// `web` sent to one node is installed on every node (any of them may run a
/// caller), listed with each holder, and cleared everywhere by service name.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_network_fault_sent_to_one_node_is_installed_where_every_caller_runs() {
    use reliaburger::smoker::types::{FaultRequest, FaultType};

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let nodes = start_spread_web_cluster("nf", base, &shutdown).await;
    let entry = &nodes[0];

    let summary = entry
        .client
        .inject_fault(&FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type: FaultType::DnsNxdomain,
            target_service: "web".to_string(),
            namespace: None,
            target_instance: None,
            target_node: None,
            duration: Duration::from_secs(120),
            injected_by: String::new(),
            reason: Some("callers everywhere".to_string()),
            include_leader: false,
            override_safety: false,
            acknowledged: true,
        })
        .await
        .expect("a destination-wide network fault should be routed to every node");
    let mut holders: Vec<String> = std::iter::once(&summary)
        .chain(&summary.routed)
        .filter_map(|fault| fault.node.clone())
        .collect();
    holders.sort();
    let mut names: Vec<String> = nodes.iter().map(|node| node.name.clone()).collect();
    names.sort();
    assert_eq!(holders, names);

    // One injection is one fault with one id, on every node (#2876).
    let listing = entry.client.list_cluster_faults().await.unwrap();
    assert_eq!(listing.faults.len(), 1, "{:?}", listing.faults);
    assert_eq!(listing.faults[0].nodes, names);
    assert_eq!(listing.faults[0].id, summary.id);

    // Clearing that id clears every node's copy.
    entry
        .client
        .clear_fault(summary.id, listing.faults[0].node.as_deref(), false)
        .await
        .expect("clear by id reaches every node's copy");
    let listing = entry.client.list_cluster_faults().await.unwrap();
    assert!(listing.faults.is_empty(), "{:?}", listing.faults);

    shutdown.cancel();
    for node in &nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// Read a followed log stream until `done` says so or `timeout` passes,
/// returning every event seen so far.
async fn read_follow_events<B: AsRef<[u8]>>(
    body: &mut (impl futures_util::Stream<Item = reqwest::Result<B>> + Unpin),
    decoder: &mut reliaburger::ketchup::sse::SseDecoder,
    events: &mut Vec<reliaburger::ketchup::sse::SseEvent>,
    timeout: Duration,
    mut done: impl FnMut(&[reliaburger::ketchup::sse::SseEvent]) -> bool,
) {
    use futures_util::StreamExt;

    let deadline = tokio::time::Instant::now() + timeout;
    while !done(events) {
        match tokio::time::timeout_at(deadline, body.next()).await {
            Ok(Some(Ok(chunk))) => events.extend(decoder.push(chunk.as_ref())),
            Ok(Some(Err(_)) | None) | Err(_) => return,
        }
    }
}

/// The nodes that produced followed lines, from their `[node instance]` prefix.
fn followed_nodes(events: &[reliaburger::ketchup::sse::SseEvent]) -> Vec<String> {
    let mut nodes: Vec<String> = events
        .iter()
        .filter(|event| event.event.is_none())
        .filter_map(|event| {
            let rest = event.data.strip_prefix('[')?;
            Some(rest.split_once(' ')?.0.to_string())
        })
        .collect();
    nodes.sort();
    nodes.dedup();
    nodes
}

/// Z2.2: `relish logs -f` and `relish top` from one node see every node.
/// The follow merges each node's lines under a `[node instance]` prefix, and
/// when a node dies mid-stream it warns and keeps streaming the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn follow_and_top_cover_every_node_and_survive_one_leaving() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let nodes = start_spread_web_cluster("lf", base, &shutdown).await;
    let entry = &nodes[0];
    // Lose a follower rather than the leader, so the test watches the
    // follow's reaction rather than an election.
    let doomed = nodes[1..]
        .iter()
        .find(|node| !*node.thinks_leader.borrow())
        .expect("a follower other than the entry node");
    let names: Vec<String> = nodes.iter().map(|node| node.name.clone()).collect();

    let top = entry.client.cluster_top().await.unwrap();
    assert!(top.warnings.is_empty(), "{:?}", top.warnings);
    let mut top_nodes: Vec<_> = top
        .rows
        .iter()
        .filter(|row| row.instance.app_name == "web")
        .map(|row| row.node.clone())
        .collect();
    top_nodes.sort();
    assert_eq!(top_nodes, names);

    let response = entry
        .client
        .http()
        .unwrap()
        .get(format!("{}/v1/logs/web/default", entry.client.base_url()))
        .query(&[("follow", "true")])
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let mut body = response.bytes_stream();
    let mut decoder = reliaburger::ketchup::sse::SseDecoder::default();
    let mut events = Vec::new();

    read_follow_events(
        &mut body,
        &mut decoder,
        &mut events,
        Duration::from_secs(20),
        |events| followed_nodes(events).len() == 3,
    )
    .await;
    assert_eq!(followed_nodes(&events), names, "lines from every node");
    let line = events
        .iter()
        .find(|event| event.data.starts_with(&format!("[{} ", doomed.name)))
        .unwrap();
    assert!(line.data.contains("tick from"), "{}", line.data);

    // Take a node away mid-stream: the follow warns about it and carries on.
    doomed._wired.shutdown.cancel();
    let before = events.len();
    read_follow_events(
        &mut body,
        &mut decoder,
        &mut events,
        Duration::from_secs(45),
        |events| {
            events[before..].iter().any(|event| {
                event.event.as_deref() == Some(reliaburger::ketchup::sse::WARNING_EVENT)
                    && event.data.contains(&doomed.name)
            })
        },
    )
    .await;
    let warned = events[before..].iter().any(|event| {
        event.event.as_deref() == Some(reliaburger::ketchup::sse::WARNING_EVENT)
            && event.data.contains(&doomed.name)
    });
    assert!(
        warned,
        "no warning about {}: {:?}",
        doomed.name,
        &events[before..]
    );
    let after_warning = events.len();
    read_follow_events(
        &mut body,
        &mut decoder,
        &mut events,
        Duration::from_secs(10),
        |events| events.len() >= after_warning + 5,
    )
    .await;
    // The survivors keep streaming. Which of them runs the rescheduled
    // replicas is the scheduler's business, not this test's.
    let survivors = followed_nodes(&events[after_warning..]);
    assert!(
        !survivors.is_empty() && !survivors.contains(&doomed.name),
        "the follow should keep streaming the survivors, got {survivors:?}"
    );

    shutdown.cancel();
    for node in &nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// The node from a `[node instance]` log line prefix.
fn line_node(line: &str) -> Option<String> {
    Some(line.strip_prefix('[')?.split_once(' ')?.0.to_string())
}

/// F07 (#365): the TUI's views read through one node and still cover the
/// cluster. The WebSocket log stream merges every node's lines and warns
/// when a node leaves; deploy history and recent events carry every node's
/// records, each tagged with its node, and name a member that stops
/// answering instead of quietly shrinking.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn tui_logs_history_and_events_cover_every_node_and_name_a_missing_one() {
    use futures_util::StreamExt;
    use reliaburger::ketchup::follow::LogFrame;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let nodes = start_spread_web_cluster("cv", base, &shutdown).await;
    let entry = &nodes[0];
    let doomed = nodes[1..]
        .iter()
        .find(|node| !*node.thinks_leader.borrow())
        .expect("a follower other than the entry node");
    let mut names: Vec<String> = nodes.iter().map(|node| node.name.clone()).collect();
    names.sort();

    // Deploy history: every node recorded its own rollout of `web`.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let history_nodes = loop {
        let view = entry.client.deploy_history("web", "default").await.unwrap();
        let mut seen: Vec<String> = view.history.iter().map(|row| row.node.clone()).collect();
        seen.sort();
        seen.dedup();
        if (view.warnings.is_empty() && seen == names) || tokio::time::Instant::now() >= deadline {
            break seen;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    assert_eq!(history_nodes, names, "deploy history from every node");

    // Events: each node's deploy event, named by its node.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let event_nodes = loop {
        let view = entry.client.events(500).await.unwrap();
        let mut seen: Vec<String> = view
            .events
            .iter()
            .filter(|event| event.app.as_deref() == Some("web"))
            .filter_map(|event| event.node.clone())
            .collect();
        seen.sort();
        seen.dedup();
        if (view.warnings.is_empty() && seen == names) || tokio::time::Instant::now() >= deadline {
            break seen;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    assert_eq!(event_nodes, names, "events from every node");

    // The WebSocket stream the TUI reads follows every node.
    let mut socket = entry.client.ws_logs("web", "default", 5).await.unwrap();
    let mut frames: Vec<LogFrame> = Vec::new();
    let followed = |frames: &[LogFrame]| {
        let mut nodes: Vec<String> = frames
            .iter()
            .filter_map(|frame| match frame {
                LogFrame::Line(line) => line_node(line),
                LogFrame::Warning(_) => None,
            })
            .collect();
        nodes.sort();
        nodes.dedup();
        nodes
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while followed(&frames) != names {
        match tokio::time::timeout_at(deadline, socket.next()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                frames.push(serde_json::from_str(&text).expect("a LogFrame"))
            }
            Ok(Some(Ok(_))) => {}
            _ => break,
        }
    }
    assert_eq!(followed(&frames), names, "WebSocket lines from every node");

    // Take a node away: the stream warns about it, history and events name it.
    doomed._wired.shutdown.cancel();
    let warned_at = tokio::time::Instant::now() + Duration::from_secs(45);
    let mut warned = false;
    while !warned {
        match tokio::time::timeout_at(warned_at, socket.next()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                if let Ok(LogFrame::Warning(warning)) = serde_json::from_str(&text) {
                    warned = warning.contains(&doomed.name);
                }
            }
            Ok(Some(Ok(_))) => {}
            _ => break,
        }
    }
    assert!(warned, "no WebSocket warning about {}", doomed.name);

    // Until gossip drops the dead node from membership, the fan-out still
    // asks it and must say it didn't answer; afterwards it simply isn't a
    // member. Either way no view may fail whole.
    let history = entry.client.deploy_history("web", "default").await.unwrap();
    assert!(
        history.history.iter().any(|row| row.node == entry.name),
        "the entry node's own history must survive a peer's loss"
    );
    let events = entry.client.events(500).await.unwrap();
    assert!(
        events
            .events
            .iter()
            .any(|event| event.node.as_deref() == Some(entry.name.as_str())),
        "the entry node's own events must survive a peer's loss"
    );

    shutdown.cancel();
    for node in &nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// Z2.3: `relish wtf` and `relish path` reach every node through the node
/// the CLI talks to. A laptop host can only reach node 1's forwarded port, so
/// neither may dial a node's own advertised address.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn wtf_and_path_reach_every_node_through_the_entry_node() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let nodes = start_spread_web_cluster("wt", base, &shutdown).await;
    // Enter through the middle node, which isn't the lowest-named one.
    let entry = &nodes[1];
    // wtf reads the council from the leader, which it finds through the
    // entry node's view; wait until every node knows the full council.
    let voters_ready = wait_until(Duration::from_secs(60), || {
        nodes.iter().all(|node| {
            node.handle.council.as_ref().is_some_and(|council| {
                let metrics = council.metrics().borrow().clone();
                metrics.membership_config.membership().voter_ids().count() == 3
                    && metrics.current_leader.is_some()
            })
        })
    })
    .await;
    assert!(voters_ready, "council never grew to three voters");

    let inputs = reliaburger::relish::wtf::collect(&entry.client, Some("web"))
        .await
        .expect("wtf collects through the entry node");
    let observed = inputs
        .cluster
        .nodes
        .value()
        .expect("node evidence is available")
        .clone();
    let mut reachable: Vec<_> = observed
        .iter()
        .filter(|node| node.agent_reachable)
        .map(|node| node.node_id.clone())
        .collect();
    reachable.sort();
    let names: Vec<_> = nodes.iter().map(|node| node.name.clone()).collect();
    assert_eq!(reachable, names, "every node answered through the relay");
    assert!(
        inputs.cluster.council.value().is_some(),
        "the leader's council view came through the relay: {:?}",
        inputs.cluster.council
    );
    // Every node reports its council backup loop (#2016); this cluster
    // configures none, which wtf's OK row says.
    let backups = inputs
        .cluster
        .backups
        .value()
        .expect("backup evidence is available")
        .clone();
    let mut reported: Vec<_> = backups
        .iter()
        .map(|node| (node.node_id.clone(), node.status.clone()))
        .collect();
    reported.sort_by(|a, b| a.0.cmp(&b.0));
    let expected: Vec<_> = names
        .iter()
        .map(|name| {
            (
                name.clone(),
                reliaburger::council::backup::BackupStatus::NotConfigured,
            )
        })
        .collect();
    assert_eq!(reported, expected);
    let cluster_wide = reliaburger::relish::wtf::WtfInputs {
        app: None,
        ..inputs.clone()
    };
    let report = reliaburger::relish::wtf::diagnose(&cluster_wide);
    assert!(
        report
            .ok
            .iter()
            .any(|ok| ok.id == "backups" && ok.description.contains("aren't configured")),
        "{report:?}"
    );
    assert!(
        !report
            .warnings
            .iter()
            .any(|finding| finding.id.starts_with("backup-")),
        "{report:?}"
    );

    let result = reliaburger::relish::path_cmd::probe_path(
        &reliaburger::onion::trace::TraceRequest {
            source: "web".to_string(),
            source_namespace: "default".to_string(),
            destination: "web".to_string(),
            destination_namespace: "default".to_string(),
            port: None,
            count: None,
        },
        &entry.client,
    )
    .await
    .expect("path probe runs on a source node");
    // The entry node runs `web` too, so the probe runs there, not on the
    // lowest-named node (#2682). A probe relayed to a node without the
    // source is `path_probes_from_the_node_relish_is_connected_to_when_it_has_an_instance`
    // in `src/bun/api/cluster_routing_tests.rs`.
    assert_eq!(result.source_node, entry.name);

    shutdown.cancel();
    for node in &nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// #710: an exec session through the node relay reaches an instance on
/// another node. The relay passes the WebSocket through under the caller's
/// own token; the target starts the command, streams it and ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn exec_attach_through_the_relay_reaches_another_node() {
    use futures_util::{SinkExt, StreamExt};
    use reliaburger::bun::exec_wire::{self, ServerControl, SessionParameters};
    use tokio_tungstenite::tungstenite::Message;

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let nodes = start_spread_web_cluster("xa", cluster_ports.base, &shutdown).await;
    let entry = &nodes[1];
    let target = &nodes[0];
    let relayed = entry.client.via_node(&target.name).unwrap();
    let parameters = SessionParameters {
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "read line; echo \"got $line\"; exit 3".into(),
        ],
        stdin: true,
        terminal: None,
        instance: None,
    };
    let mut socket = relayed
        .exec_session("web", "default", &parameters)
        .await
        .expect("the relay opens a session on the target");
    let next_text = |message: Option<Result<Message, _>>| match message {
        Some(Ok(Message::Text(text))) => serde_json::from_str::<ServerControl>(&text).unwrap(),
        other => panic!("expected a control message, got {other:?}"),
    };
    let started = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .unwrap();
    match next_text(started) {
        ServerControl::Started { node, .. } => assert_eq!(node, target.name),
        other => panic!("expected started, got {other:?}"),
    }
    socket
        .send(Message::Binary(
            exec_wire::data_message(exec_wire::STDIN, b"through the relay\n").into(),
        ))
        .await
        .unwrap();
    let mut stdout = Vec::new();
    let exit = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Binary(bytes))) => {
                    let (stream, data) = exec_wire::split_data(&bytes).unwrap();
                    assert_eq!(stream, exec_wire::STDOUT);
                    stdout.extend_from_slice(data);
                }
                other => break next_text(other),
            }
        }
    })
    .await
    .expect("the session never ended");
    assert_eq!(String::from_utf8_lossy(&stdout), "got through the relay\n");
    assert_eq!(exit, ServerControl::Exit { code: Some(3) });

    // A token that can't exec gets the target's refusal back through the
    // relay, before any session starts.
    let reader = entry
        .client
        .with_token("not-a-token")
        .via_node(&target.name)
        .unwrap();
    let refused = reader.exec_session("web", "default", &parameters).await;
    assert!(
        matches!(
            refused,
            Err(reliaburger::relish::RelishError::ApiError {
                status: 401 | 403,
                ..
            })
        ),
        "{refused:?}"
    );

    shutdown.cancel();
    for node in &nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// An app its namespace's quota can't fit isn't placed, and Brioche's app
/// page on every node says why, from the council's reason, whatever the
/// shared rollup (#1789) calls its state.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn brioche_says_why_a_quota_blocked_app_isnt_placed_on_every_node() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("quota1", base, vec![], &shutdown).await;
    let n2 = start_node("quota2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("quota3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let config = reliaburger::config::Config::parse(
        r#"
        [namespace.shop]
        cpu = "1"

        [app.big]
        namespace = "shop"
        script = "exec sleep 600"
        replicas = 2
        cpu = "1000m-1000m"
    "#,
    )
    .unwrap();
    let mut pages = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_apply = tokio::time::Instant::now() - Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        if last_apply.elapsed() >= Duration::from_secs(8) {
            let _ = tokio::time::timeout(Duration::from_secs(5), n1.client.apply(&config)).await;
            last_apply = tokio::time::Instant::now();
        }
        pages.clear();
        for node in nodes {
            let response = node
                .client
                .http()
                .unwrap()
                .get(format!("{}/ui/app/big/shop", node.client.base_url()))
                .send()
                .await;
            if let Ok(response) = response
                && response.status().is_success()
            {
                pages.push(response.text().await.unwrap_or_default());
            }
        }
        if pages.len() == nodes.len()
            && pages
                .iter()
                .all(|html| html.contains("Not placed, blocked:"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(pages.len(), nodes.len(), "every node serves the page");
    for html in &pages {
        assert!(html.contains("Not placed, blocked:"), "{html}");
        assert!(html.contains("would exceed CPU quota"), "{html}");
        assert!(html.contains("Ready: <strong>0/2</strong>"), "{html}");
    }
    for node in nodes {
        let placed = node
            .client
            .status()
            .await
            .expect("node must serve status")
            .iter()
            .filter(|s| s.app_name == "big")
            .count();
        assert_eq!(placed, 0, "{} placed none", node.name);
    }
    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn ingress_reaches_nodes_without_local_replicas() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("ingress1", base, vec![], &shutdown).await;
    let n2 = start_node("ingress2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("ingress3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let port = cluster_support::listening_port();
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 1
        port = {port}
        [app.web.ingress]
        host = "remote.local"
    "#,
    ))
    .unwrap();
    assert_listening_on_app_ports(&config);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut converged = false;
    let mut last_apply = tokio::time::Instant::now() - Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        if last_apply.elapsed() >= Duration::from_secs(8) {
            let _ = tokio::time::timeout(Duration::from_secs(5), n1.client.apply(&config)).await;
            last_apply = tokio::time::Instant::now();
        }
        let mut routed_nodes = 0;
        let mut instances = 0;
        for node in nodes {
            let routes = node.client.routes().await.expect("node must serve routes");
            if routes
                .iter()
                .any(|r| r.host == "remote.local" && r.healthy_backends == 1)
            {
                routed_nodes += 1;
            }
            instances += node
                .client
                .status()
                .await
                .expect("node must serve status")
                .iter()
                .filter(|s| s.app_name == "web")
                .count();
        }
        if instances == 1 && routed_nodes == 3 {
            converged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if converged {
        for node in nodes {
            let instances = node.client.cluster_status().await.unwrap();
            assert_eq!(instances.len(), 1);
            assert_eq!(instances[0].instance.app_name, "web");
            assert!(!instances[0].node.is_empty());
            for path in [
                "/ui/app/web/default",
                "/ui/fragment/app/web/default/instances",
            ] {
                let response = node
                    .client
                    .http()
                    .unwrap()
                    .get(format!("{}{path}", node.client.base_url()))
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let html = response.text().await.unwrap();
                assert!(status.is_success(), "{path} answered {status}: {html}");
                assert!(
                    html.contains(&instances[0].instance.id),
                    "{path} must show the remote instance on every node: {html}"
                );
            }
        }
    }
    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.unwrap();
        }
    }
    assert!(
        converged,
        "all three ingress nodes must see the single healthy replica"
    );
}

/// #3213: a node that joins a cluster serves ingress before the cluster's
/// routes reach it. Until they do it answers a routed host 503 with
/// `Retry-After` (try again, or try another node), never 404, which tells
/// the client the app doesn't exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_joining_node_answers_503_not_404_until_its_routes_arrive() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("joining1", base, vec![], &shutdown).await;
    let n2 = start_node("joining2", base + 4, vec![local(base)], &shutdown).await;
    let port = cluster_support::listening_port();
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 1
        port = {port}
        [app.web.ingress]
        host = "joined.local"
    "#,
    ))
    .unwrap();
    assert_listening_on_app_ports(&config);

    // The app is routed on both founding nodes before the third joins.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_apply = tokio::time::Instant::now() - Duration::from_secs(8);
    let mut routed = false;
    while !routed && tokio::time::Instant::now() < deadline {
        if last_apply.elapsed() >= Duration::from_secs(8) {
            let _ = tokio::time::timeout(Duration::from_secs(5), n1.client.apply(&config)).await;
            last_apply = tokio::time::Instant::now();
        }
        routed = true;
        for node in [&n1, &n2] {
            let routes = node.client.routes().await.expect("node must serve routes");
            routed &= routes
                .iter()
                .any(|r| r.host == "joined.local" && r.healthy_backends == 1);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(routed, "both founding nodes must route joined.local");

    // The third node joins, and its ingress serves from the moment it can.
    let n3 = start_node("joining3", base + 8, vec![local(base)], &shutdown).await;
    let bound = reliaburger::wrapper::proxy::bind_proxy(
        reliaburger::wrapper::types::WrapperConfig {
            http_port: 0,
            https_port: 0,
            ..Default::default()
        },
        Arc::clone(&n3._wired.routing_table),
        shutdown.clone(),
    )
    .await
    .expect("bind the joining node's ingress");
    let http_port = bound.http_addr.port();
    tokio::spawn(async move {
        bound.serve().await.ok();
    });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    let mut answers: Vec<(u16, Option<String>)> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut arrived = false;
    while tokio::time::Instant::now() < deadline {
        let Ok(response) = client
            .get(format!("http://127.0.0.1:{http_port}/"))
            .header("host", "joined.local")
            .send()
            .await
        else {
            continue;
        };
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        // Read the table after the answer: if the route still isn't there,
        // the answer was certainly given before it arrived. Read before
        // asking, a route landing mid-request was counted as "before" and
        // its 502 failed the test (29 Dec 2026).
        let had_route = n3
            ._wired
            .routing_table
            .read()
            .await
            .lookup("joined.local", "/")
            .is_some();
        answers.push((response.status().as_u16(), retry_after));
        if had_route {
            arrived = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    shutdown.cancel();
    for node in [&n1, &n2, &n3] {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
    assert!(
        arrived,
        "joined.local never reached the joining node: {answers:?}"
    );
    assert!(
        answers.iter().all(|(status, _)| *status != 404),
        "the joining node answered 404 for a routed host: {answers:?}"
    );
    let before = &answers[..answers.len() - 1];
    assert!(
        !before.is_empty(),
        "the routes arrived before the ingress first answered, so the wait went untested"
    );
    assert!(
        before
            .iter()
            .all(|(status, retry)| *status == 503 && retry.as_deref() == Some("1")),
        "before its routes arrived the joining node must answer 503 with Retry-After: {answers:?}"
    );
}

/// Wait for the same live evidence that the fault API actually reads. The
/// membership-table task can lag the underlying gossip watch after reversal.
async fn wait_for_fault_admission_views(nodes: &[&Node]) -> usize {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let leader_id = nodes[0]
                .handle
                .council
                .as_ref()
                .unwrap()
                .metrics()
                .borrow()
                .current_leader;
            let mut ready = leader_id.is_some();
            for node in nodes {
                let council = node.handle.council.as_ref().unwrap();
                let metrics = council.metrics().borrow().clone();
                let membership = metrics.membership_config.membership();
                let table = node.membership_table.read().await;
                ready &= metrics.current_leader == leader_id
                    && membership.voter_ids().count() == nodes.len()
                    && membership.get_joint_config().len() == 1
                    && nodes.iter().all(|peer| {
                        peer_state(node, &peer.name)
                            == Some(reliaburger::mustard::state::NodeState::Alive)
                            && table.iter().any(|member| member.node_id.0 == peer.name)
                    });
                drop(table);
                ready &= council
                    .desired_state()
                    .await
                    .node_fault_reservations
                    .active
                    .is_none();
            }
            if ready {
                let index = nodes
                    .iter()
                    .position(|node| {
                        Some(reliaburger::cluster::identity::raft_id_from_name(
                            &node.name,
                        )) == leader_id
                    })
                    .unwrap();
                if nodes[index]
                    .handle
                    .council
                    .as_ref()
                    .unwrap()
                    .is_leader()
                    .await
                {
                    return index;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("all fault-admission views must converge with no active reservation")
}

/// C06: requests sent through different APIs share one committed reservation.
/// A leader failure retains that ownership until target-side reversal is proven.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node reservation acceptance; run with make test-cluster"]
async fn concurrent_node_kills_and_leader_change_preserve_reserved_capacity() {
    use reliaburger::mustard::state::NodeState;
    use reliaburger::smoker::types::{FaultRequest, FaultType};
    let auth = NodeFaultAuth::admin("reservation-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 =
        start_node_with_auth("reservation1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "reservation2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth(
        "reservation3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    let leader = nodes[wait_for_fault_admission_views(&nodes).await];
    let followers: Vec<_> = nodes
        .iter()
        .filter(|node| node.name != leader.name)
        .copied()
        .collect();
    let request = |target: &Node, duration| FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::NodeKill {
            kill_containers: false,
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some(target.name.clone()),
        duration,
        injected_by: "untrusted-body".into(),
        reason: Some("concurrent reservation acceptance".into()),
        include_leader: true,
        override_safety: true,
        acknowledged: true,
    };
    let first = request(followers[0], Duration::from_secs(30));
    let second = request(followers[1], Duration::from_secs(30));
    let (left, right) = tokio::join!(
        followers[0].client.inject_fault(&first),
        followers[1].client.inject_fault(&second),
    );
    assert_eq!(
        usize::from(left.is_ok()) + usize::from(right.is_ok()),
        1,
        "exactly one competing kill may be admitted: {left:?}, {right:?}"
    );
    assert_eq!(
        nodes
            .iter()
            .filter(|node| node.handle.partition_blocklists.node_gate.is_quiesced())
            .count(),
        1,
        "exactly one transport gate may close, regardless of HTTP outcomes"
    );
    let (target, summary) = match (left, right) {
        (Ok(summary), Err(_)) => (followers[0], summary),
        (Err(_), Ok(summary)) => (followers[1], summary),
        _ => unreachable!("checked one admission"),
    };
    let council = leader.handle.council.as_ref().unwrap();
    let reservation = council
        .desired_state()
        .await
        .node_fault_reservations
        .active
        .unwrap();
    assert_eq!(
        reservation.request.target_node.as_deref(),
        Some(target.name.as_str())
    );
    target
        .client
        .clear_fault(summary.id, Some(&target.name), true)
        .await
        .unwrap();
    // The kill on the leader has to outlast the election, the new leader's
    // inheritance and the refusal check below, since its expiry frees the
    // capacity those check. At 12 s a busy host's election and checks
    // could run past it (#2955); its expiry is still what ends the test.
    const LEADER_KILL: Duration = Duration::from_secs(45);
    let (old_leader, sender) = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let leader = nodes[wait_for_fault_admission_views(&nodes).await];
            let sender = nodes
                .iter()
                .find(|node| node.name != leader.name)
                .copied()
                .unwrap();
            match sender
                .client
                .inject_fault(&request(leader, LEADER_KILL))
                .await
            {
                Ok(_) => break (leader, sender),
                // This exact refusal precedes reservation/mutation. Membership
                // can change between our probe and the API's own safety check.
                Err(reliaburger::relish::RelishError::ApiError { status: 503, body })
                    if body
                        == "node fault safety cannot map the council leader to live membership" => {
                }
                Err(error) => panic!("leader fault admission failed: {error}"),
            }
        }
    })
    .await
    .expect("leader fault admission did not converge");
    let mut inherited = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        for node in nodes.iter().filter(|node| node.name != old_leader.name) {
            if *node.thinks_leader.borrow() {
                inherited = node
                    .handle
                    .council
                    .as_ref()
                    .unwrap()
                    .desired_state()
                    .await
                    .node_fault_reservations
                    .active;
                if inherited.is_some() {
                    break;
                }
            }
        }
        if inherited.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let inherited = inherited.expect("new leader must inherit the outstanding reservation");
    assert!(inherited.sequence > reservation.sequence);
    assert_eq!(
        inherited.request.target_node.as_deref(),
        Some(old_leader.name.as_str())
    );
    let refused = sender
        .client
        .inject_fault(&request(sender, Duration::from_secs(5)))
        .await;
    assert!(
        refused.is_err(),
        "leader change must not free fault capacity"
    );
    assert!(sender.client.list_faults().await.unwrap().is_empty());
    let deadline = tokio::time::Instant::now() + LEADER_KILL + Duration::from_secs(40);
    loop {
        let current = nodes
            .iter()
            .find(|node| *node.thinks_leader.borrow())
            .copied();
        if let Some(current) = current {
            let state = current
                .handle
                .council
                .as_ref()
                .unwrap()
                .desired_state()
                .await;
            if state.node_fault_reservations.active.is_none()
                && peer_state(current, &old_leader.name) == Some(NodeState::Alive)
            {
                break;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            let faults = old_leader.client.list_faults().await;
            let views: Vec<_> = nodes
                .iter()
                .map(|node| {
                    (
                        node.name.clone(),
                        *node.thinks_leader.borrow(),
                        peer_state(node, &old_leader.name),
                        node.handle.partition_blocklists.node_gate.is_quiesced(),
                    )
                })
                .collect();
            panic!(
                "expiry and confirmed reversal must recover capacity after election; faults={faults:?}, views={views:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    shutdown.cancel();
    for node in nodes {
        node.handle.council.as_ref().unwrap().shutdown().await.ok();
    }
}

/// `GET /v1/audit?cluster=true` asks every node for its own durable log
/// and merges the answers by time (#685).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "multi-node audit query acceptance; run with make test-cluster"]
async fn cluster_audit_query_merges_every_node() {
    let auth = NodeFaultAuth::admin("audit-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node_with_auth("audit1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "audit2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth(
        "audit3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(60), || nodes.iter().all(|node| {
            node.handle.council.as_ref().is_some_and(|council| {
                let metrics = council.metrics().borrow().clone();
                metrics.current_leader.is_some()
                    && metrics.membership_config.membership().voter_ids().count() == 3
            })
        }))
        .await
    );
    // One audited action through each node: each records it in its own log
    // (and the leader again, for the ones forwarded to it: these nodes talk
    // plaintext, so no certificate proves a forward came from a node, #3143).
    for node in nodes {
        let manifest = format!("[namespace.from-{}]\nmax_apps = 1\n", node.name);
        let response = reqwest::Client::new()
            .post(format!("{}/v1/apply", node.client.base_url()))
            .bearer_auth(&auth.plaintext)
            .body(manifest)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{status}: {body}");
    }
    let filter = reliaburger::bun::audit::AuditFilter {
        action: Some("app.applied".to_string()),
        ..reliaburger::bun::audit::AuditFilter::default()
    };
    // Every node answers once gossip has shown the querying node all three.
    let mut listing = reliaburger::bun::audit::AuditListing::default();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(answer) = n1.client.audit(&filter, true).await {
            listing = answer;
            let recorded_on: std::collections::BTreeSet<_> = listing
                .records
                .iter()
                .filter_map(|record| record.node.clone())
                .collect();
            if listing.warnings.is_empty() && recorded_on.len() == 3 {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cluster audit query never merged all three nodes: {listing:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let names: std::collections::BTreeSet<_> = listing
        .records
        .iter()
        .filter_map(|record| record.node.clone())
        .collect();
    assert_eq!(
        names,
        ["audit1", "audit2", "audit3"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    // Merged oldest first.
    assert!(
        listing
            .records
            .windows(2)
            .all(|pair| pair[0].timestamp <= pair[1].timestamp)
    );
    for node in nodes {
        let namespace = format!("from-{}", node.name);
        assert!(
            listing
                .records
                .iter()
                .any(|record| record.node.as_deref() == Some(node.name.as_str())
                    && record.namespace.as_deref() == Some(namespace.as_str())),
            "{} did not record its own apply: {listing:?}",
            node.name
        );
    }
    // Without `cluster`, a node answers from its own log only.
    let local = n2.client.audit(&filter, false).await.unwrap();
    assert!(!local.records.is_empty());
    assert!(
        local
            .records
            .iter()
            .all(|record| record.node.as_deref() == Some("audit2"))
    );
    shutdown.cancel();
    for node in nodes {
        node.handle.council.as_ref().unwrap().shutdown().await.ok();
    }
}

/// Administrative apply must retain the user's authority at the leader.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "multi-node apply forwarding acceptance; run with make test-cluster"]
async fn follower_apply_preserves_user_authority_for_administrative_manifests() {
    use reliaburger::sesame::types::{ApiRole, TokenScope};
    let auth = NodeFaultAuth::admin("apply-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node_with_auth("apply1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "apply2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth(
        "apply3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(60), || nodes.iter().all(|node| {
            node.handle.council.as_ref().is_some_and(|council| {
                let metrics = council.metrics().borrow().clone();
                metrics.current_leader.is_some()
                    && metrics.membership_config.membership().voter_ids().count() == 3
            })
        }))
        .await
    );
    let follower = nodes
        .iter()
        .find(|node| !*node.thinks_leader.borrow())
        .unwrap();
    let manifest = "[namespace.release]\nmax_apps = 2\n[permission.ci]\nactions = [\"deploy\"]\napps = [\"web\"]\nnamespaces = [\"release\"]\n";
    let response = reqwest::Client::new()
        .post(format!("{}/v1/apply", follower.client.base_url()))
        .bearer_auth(&auth.plaintext)
        .body(manifest)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    assert!(content_type.starts_with("text/event-stream"));
    assert!(body.contains("committed to the cluster"), "{body}");
    assert!(!body.contains("error"), "{body}");
    let leader = nodes
        .iter()
        .find(|node| *node.thinks_leader.borrow())
        .unwrap();
    let state = leader
        .handle
        .council
        .as_ref()
        .unwrap()
        .desired_state()
        .await;
    assert_eq!(state.namespaces["release"].max_apps, Some(2));
    assert!(state.permissions.contains_key("ci"));

    // A follower can temporarily lag credential revocation. The leader's
    // refusal must retain its HTTP status and plain-text body at the client.
    let replacement = reliaburger::sesame::token::create_token(
        "replacement-admin",
        ApiRole::Admin,
        TokenScope::default(),
        None,
    )
    .unwrap();
    *leader.token_store.as_ref().unwrap().write().await = vec![replacement.token];
    let response = reqwest::Client::new()
        .post(format!("{}/v1/apply", follower.client.base_url()))
        .bearer_auth(&auth.plaintext)
        .body(manifest)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn capacity_refusal_from_the_live_scheduler_forwards_without_committing_an_app() {
    use reliaburger::meat::scheduler::ScheduleError;
    use reliaburger::relish::RelishError;
    let auth = NodeFaultAuth::admin("capacity-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node_with_auth("cap1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "cap2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth("cap3", base + 8, vec![local(base)], &shutdown, Some(auth)).await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(40), || nodes.iter().any(|node| {
            *node.thinks_leader.borrow()
                && node.handle.council.as_ref().is_some_and(|council| {
                    council
                        .metrics()
                        .borrow()
                        .membership_config
                        .membership()
                        .voter_ids()
                        .count()
                        == 3
                })
        }))
        .await
    );
    let follower = nodes
        .iter()
        .find(|node| !*node.thinks_leader.borrow())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let peers = follower.client.nodes().await.unwrap();
            if peers.len() == 3 && peers.iter().all(|peer| peer.api_address.is_some()) {
                let expected = [("cap1", base + 3), ("cap2", base + 7), ("cap3", base + 11)];
                for (id, port) in expected {
                    let peer = peers.iter().find(|peer| peer.node_id == id).unwrap();
                    assert_eq!(peer.api_address, Some(local(port)));
                    // Every node requires the original bearer identity. A successful
                    // read also proves that each advertised endpoint is serving.
                    follower
                        .client
                        .for_node(peer)
                        .unwrap()
                        .status()
                        .await
                        .unwrap();
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let lease = follower
        .client
        .create_test_lease(120, Some("rbtest-capacity-contract"))
        .await
        .unwrap();
    let mut config = reliaburger::config::Config::parse(&format!(
        "[app.capacity]\nscript = \"exec sleep 300\"\ncpu = \"100000m\"\nmemory = \"1Mi\"\nnamespace = \"{}\"\n", lease.namespace
    )).unwrap();
    let app_id = reliaburger::meat::AppId::new("capacity", &lease.namespace);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match follower
                .client
                .apply_capacity_with_lease(&config, &lease.lease_id)
                .await
            {
                Err(RelishError::SchedulingRejected(ScheduleError::NoEligibleNodes {
                    app_id: rejected,
                })) => {
                    assert_eq!(rejected, app_id);
                    break;
                }
                Err(RelishError::ApiError { status: 503, .. }) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                other => panic!("expected typed scheduling refusal, got {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    let leader = nodes
        .iter()
        .find(|node| *node.thinks_leader.borrow())
        .unwrap();
    assert!(
        !leader
            .handle
            .council
            .as_ref()
            .unwrap()
            .desired_state()
            .await
            .apps
            .contains_key(&app_id)
    );
    assert!(follower.client.cluster_status().await.unwrap().is_empty());

    // ProcessGrill deliberately refuses resource limits. The oversized spec
    // exercises scheduler refusal before deployment; the runnable fixture uses
    // this runtime's supported contract. Real capacity benchmarks require OCI.
    let spec = config.app.get_mut("capacity").unwrap();
    spec.cpu = None;
    spec.memory = None;
    follower
        .client
        .apply_capacity_with_lease(&config, &lease.lease_id)
        .await
        .unwrap();
    let running = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let rows = follower.client.cluster_status().await.unwrap();
            if rows
                .iter()
                .filter(|row| {
                    row.instance.app_name == "capacity"
                        && row.instance.namespace == lease.namespace
                        && row.instance.is_ready()
                })
                .count()
                == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if running.is_err() {
        for node in nodes {
            eprintln!(
                "{}: status {:?}; deploys {:?}",
                node.name,
                node.client.status().await,
                node.client.deploy_operations().await
            );
        }
    }
    running.expect("accepted workload must actually run");
    assert!(matches!(
        follower
            .client
            .apply_capacity_with_lease(&config, &lease.lease_id)
            .await,
        Err(RelishError::SchedulingRejected(
            ScheduleError::InvalidSpec { .. }
        ))
    ));
    follower
        .client
        .release_test_lease(&lease.lease_id)
        .await
        .unwrap();
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node leased storage acceptance; run with make test-cluster"]
async fn leased_storage_cleanup_waits_for_former_placements_and_failed_deletion() {
    let auth = NodeFaultAuth::admin("storage-admin");
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node_with_auth("storage1", base, vec![], &shutdown, Some(auth.clone())).await;
    let n2 = start_node_with_auth(
        "storage2",
        base + 4,
        vec![local(base)],
        &shutdown,
        Some(auth.clone()),
    )
    .await;
    let n3 = start_node_with_auth(
        "storage3",
        base + 8,
        vec![local(base)],
        &shutdown,
        Some(auth),
    )
    .await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(40), || nodes.iter().any(|node| *node
            .thinks_leader
            .borrow()
            && node
                .handle
                .council
                .as_ref()
                .unwrap()
                .metrics()
                .borrow()
                .membership_config
                .membership()
                .voter_ids()
                .count()
                == 3))
        .await
    );
    let leader = nodes
        .iter()
        .find(|node| *node.thinks_leader.borrow())
        .unwrap();
    let lease = leader
        .client
        .create_test_lease(120, Some("rbtest-storage-contract"))
        .await
        .unwrap();
    let mut config = reliaburger::config::Config::parse(&format!("[app.web]\nimage = 'app:v1'\ncommand = ['sleep', '120']\nreplicas = 3\nnamespace = '{}'\n[[app.web.volumes]]\npath = '/data'\n", lease.namespace)).unwrap();
    leader
        .client
        .apply_with_lease(&config, &lease.lease_id)
        .await
        .unwrap();
    let roots: Vec<_> = ["storage1", "storage2", "storage3"]
        .into_iter()
        .map(|name| data_root().join(name).join("volumes"))
        .collect();
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let rows = leader.client.cluster_status().await.unwrap();
            if rows
                .iter()
                .filter(|row| row.instance.namespace == lease.namespace && row.instance.is_ready())
                .count()
                == 3
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("three real leased processes must run");
    let owned: Vec<_> = roots
        .iter()
        .filter(|root| root.join(&lease.namespace).join("web/data").exists())
        .collect();
    assert!(
        owned.len() >= 2,
        "the fixture must cover multiple placement owners"
    );
    for root in &owned {
        std::fs::write(
            root.join(&lease.namespace).join("web/data/marker"),
            "preserve until lease retirement",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("default/ordinary/data")).unwrap();
        std::fs::write(root.join("default/ordinary/data/keep"), "ordinary data").unwrap();
    }
    config.app.get_mut("web").unwrap().replicas = reliaburger::config::types::Replicas::Fixed(1);
    leader
        .client
        .apply_with_lease(&config, &lease.lease_id)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let rows = leader.client.cluster_status().await.unwrap();
            if rows
                .iter()
                .filter(|row| row.instance.namespace == lease.namespace && row.instance.is_ready())
                .count()
                == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("scale-down must retire former runtimes");
    for root in &owned {
        assert!(
            root.join(&lease.namespace).join("web/data/marker").exists(),
            "rebalance deleted storage"
        );
    }
    let blocked_root = owned[0];
    let blocker = blocked_root
        .join(".snapshots")
        .join(&lease.namespace)
        .join("web");
    std::fs::create_dir_all(&blocker).unwrap();
    // No DELETE or client heartbeat follows this renewal: the server reaper
    // must own both expiry and eventual storage cleanup.
    leader
        .client
        .renew_test_lease(&lease.lease_id, 3)
        .await
        .unwrap();
    {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let state = leader
                    .handle
                    .council
                    .as_ref()
                    .unwrap()
                    .desired_state()
                    .await;
                if state.test_leases.get(&lease.lease_id).is_some_and(|lease| {
                    matches!(
                        lease.state,
                        reliaburger::testkit::lease::TestLeaseState::Cleaning { .. }
                    )
                }) && owned
                    .iter()
                    .skip(1)
                    .all(|root| !root.join(&lease.namespace).join("web").exists())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("unblocked owners must retire while one storage owner remains");
    }
    assert!(
        blocked_root
            .join(&lease.namespace)
            .join("web/data/marker")
            .exists()
    );
    std::fs::remove_dir(&blocker).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if !leader
                .handle
                .council
                .as_ref()
                .unwrap()
                .desired_state()
                .await
                .test_leases
                .contains_key(&lease.lease_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("expiry must finish after the final storage owner is repaired");
    for root in owned {
        assert!(!root.join(&lease.namespace).join("web").exists());
        assert!(
            !root
                .join(".test-storage")
                .join(format!("{}__web.checkpoint", lease.namespace))
                .exists()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("default/ordinary/data/keep")).unwrap(),
            "ordinary data"
        );
    }
    shutdown.cancel();
}

/// The app spec the council holds for `web`.
async fn desired_web(node: &Node) -> Option<reliaburger::config::app::AppSpec> {
    node.handle
        .council
        .as_ref()?
        .desired_state()
        .await
        .apps
        .get(&reliaburger::meat::AppId::new("web", "default"))
        .cloned()
}

/// The `VERSION` a `web` spec rolled out by [`roll_web_out`] carries. A host
/// app has no image tag to tell its versions apart (#914).
fn web_version(spec: &reliaburger::config::app::AppSpec) -> Option<&str> {
    match spec.env.get("VERSION")? {
        reliaburger::config::types::EnvValue::Plain(version) => Some(version),
        _ => None,
    }
}

/// Apply `web` at version `tag` with two replicas until the council holds it
/// and two replicas run.
async fn roll_web_out(nodes: &[&Node], tag: &str) {
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 2
        [app.web.env]
        VERSION = "{tag}"
    "#
    ))
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut last_apply: Option<tokio::time::Instant> = None;
    loop {
        let spec = desired_web(nodes[0]).await;
        if spec.as_ref().and_then(web_version) == Some(tag) && live_web_instances(nodes).await == 2
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "web {tag} never ran two replicas"
        );
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let _ =
                tokio::time::timeout(Duration::from_secs(15), nodes[0].client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// #459: `relish rollback` through a node that never ran the app. It used
/// to read only that node's own deploy history, find nothing and answer
/// 404; and a node that had run it recorded its *share* of the replicas,
/// which a rollback re-applied as the whole app's count. Now the previous
/// version comes from every node's history, at the app's current scale.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn rolling_back_through_a_node_that_never_ran_the_app_keeps_its_scale() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("rb1", base, vec![], &shutdown).await;
    let n2 = start_node("rb2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("rb3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    roll_web_out(&nodes, "v1").await;
    roll_web_out(&nodes, "v2").await;
    // Let every node finish recording its rollout of v2.
    tokio::time::sleep(Duration::from_secs(5)).await;

    // Two replicas on three nodes: one node never ran web.
    let running: Vec<String> = web_instance_ids(&nodes)
        .await
        .iter()
        .map(|placed| placed.split_once('/').unwrap().0.to_string())
        .collect();
    let bystander = nodes
        .iter()
        .find(|node| !running.contains(&node.name))
        .expect("a node without a web replica");

    // A follower that can't name the leader yet answers 503 and asks to be
    // retried; that's the forwarding settling, not this test's subject. Any
    // other refusal, a 404 above all (the old "no previous deploy here"),
    // fails at once.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        match tokio::time::timeout(
            Duration::from_secs(30),
            bystander.client.rollback("web", "default"),
        )
        .await
        .expect("rollback did not hang")
        {
            Ok(()) => break,
            Err(reliaburger::relish::RelishError::ApiError { status: 503, .. })
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(error) => panic!("rollback through a node that never ran the app: {error}"),
        }
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let spec = desired_web(&n1).await.expect("web is still desired");
        if web_version(&spec) == Some("v1") {
            assert_eq!(
                spec.replicas,
                reliaburger::config::Replicas::Fixed(2),
                "a rollback must keep the app's scale, not one node's share"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the rollback never restored v1: {:?}",
            spec.image
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    shutdown.cancel();
}

/// #2858: `relish set env` through a follower is a deploy like an apply's.
/// The leader changes the spec it holds, the new spec rolls out on every
/// node that runs the app, and each of them records it in its deploy
/// history. Unsetting a key is a second deploy.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn set_env_through_a_follower_rolls_out_a_new_spec_into_history() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("se1", base, vec![], &shutdown).await;
    let n2 = start_node("se2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("se3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    roll_web_out(&nodes, "v1").await;
    wait_for_released_web(&n1, 1).await;
    let history_rows =
        |view: reliaburger::bun::cluster_view::ClusterDeployHistory| view.history.len();
    let before = history_rows(n1.client.deploy_history("web", "default").await.unwrap());

    let follower = nodes
        .iter()
        .find(|n| !*n.thinks_leader.borrow())
        .expect("a follower");
    let set_env = |set: &[(&str, &str)], unset: &[&str]| {
        let set: std::collections::BTreeMap<String, String> = set
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        let unset: Vec<String> = unset.iter().map(|key| key.to_string()).collect();
        async move {
            // A follower that can't name the leader yet answers 503 and
            // asks to be retried; anything else fails at once.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                match tokio::time::timeout(
                    Duration::from_secs(30),
                    follower
                        .client
                        .set_env("web", "default", &set, &unset, false),
                )
                .await
                .expect("set env did not hang")
                {
                    Ok(()) => return,
                    Err(reliaburger::relish::RelishError::ApiError { status: 503, .. })
                        if tokio::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    Err(error) => panic!("set env through a follower: {error}"),
                }
            }
        }
    };

    set_env(&[("VERSION", "v2"), ("POOL_SIZE", "12")], &[]).await;
    let spec = desired_web(&n1).await.expect("web is still desired");
    assert_eq!(web_version(&spec), Some("v2"));
    assert_eq!(
        spec.env.get("POOL_SIZE").map(|value| value.as_str()),
        Some("12")
    );
    assert_eq!(
        spec.replicas,
        reliaburger::config::Replicas::Fixed(2),
        "set env changes the env and nothing else"
    );
    // The new spec rolled out on every node that runs web, as an apply's
    // would, and the nodes recorded it.
    wait_for_released_web(&n1, 2).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let after = history_rows(n1.client.deploy_history("web", "default").await.unwrap());
        if after > before {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "deploy history never recorded the env change: {before} row(s) before, {after} after"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    set_env(&[], &["POOL_SIZE"]).await;
    let spec = desired_web(&n1).await.expect("web is still desired");
    assert!(!spec.env.contains_key("POOL_SIZE"), "{:?}", spec.env);
    assert_eq!(web_version(&spec), Some("v2"));
    wait_for_released_web(&n1, 3).await;
    shutdown.cancel();
}

/// The council's rollout record for `web` (#692).
async fn web_rollouts(node: &Node) -> Option<reliaburger::meat::deploy_types::AppRollouts> {
    node.handle
        .council
        .as_ref()?
        .desired_state()
        .await
        .rollouts
        .get(&reliaburger::meat::AppId::new("web", "default"))
        .cloned()
}

/// Wait until the council records `count` specs of `web` that rolled out on
/// every node.
async fn wait_for_released_web(node: &Node, count: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let released = web_rollouts(node)
            .await
            .map_or(0, |rollouts| rollouts.released.len());
        if released >= count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the council never recorded {count} rolled-out spec(s) of web, only {released}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Check that the test stands in for every app in `config` on its `port`,
/// so each one's implicit TCP check passes (#634): the in-process nodes
/// share this host, so their replicas couldn't each bind it. Every port
/// comes from [`cluster_support::listening_port`], one of the test's own;
/// a fixed port fails here (#3078).
fn assert_listening_on_app_ports(config: &reliaburger::config::Config) {
    for app in config.app.values() {
        if let Some(port) = app.port {
            cluster_support::assert_listening(port);
        }
    }
}

/// Apply `toml` through `node` until the council holds its `web` spec.
async fn apply_web(node: &Node, toml: &str) {
    let config = reliaburger::config::Config::parse(toml).unwrap();
    assert_listening_on_app_ports(&config);
    // A host `script` app's version is its script (#914).
    let web = config.app.get("web").unwrap();
    let wanted = (web.command.clone(), web.script.clone());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let desired = desired_web(node)
            .await
            .map(|spec| (spec.command, spec.script));
        if desired == Some(wanted.clone()) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the council never took the new web spec"
        );
        let _ = tokio::time::timeout(Duration::from_secs(15), node.client.apply(&config)).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Running `web` instances on each node, and the ids of those that came
/// from a rollout (`-g{generation}-`).
async fn web_rollout_view(nodes: &[&Node]) -> (Vec<usize>, Vec<String>) {
    let mut running = Vec::new();
    let mut generated = Vec::new();
    for node in nodes {
        let statuses = node.client.status().await.unwrap_or_default();
        running.push(
            statuses
                .iter()
                .filter(|s| s.app_name == "web" && s.is_ready())
                .count(),
        );
        generated.extend(
            statuses
                .iter()
                .filter(|s| s.app_name == "web" && s.id.contains("-g"))
                .map(|s| format!("{}/{}", node.name, s.id)),
        );
    }
    (running, generated)
}

/// #692 (D10-C): one replica per node, rolling stop-first. When every node
/// rolled its share at once, all three replicas were down together for the
/// length of a replacement. Released one node at a time, two of the three
/// keep serving throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn three_node_one_per_node_app_keeps_two_replicas_serving_during_redeploy() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let port = cluster_support::listening_port();
    let cluster =
        start_spread_cluster_running("rs", cluster_ports.base, &shutdown, &spread_web(port)).await;
    let nodes: Vec<&Node> = cluster.iter().collect();
    wait_for_released_web(nodes[0], 1).await;

    // Stop-first on each node, and three seconds of init before the new
    // replica runs, so a node mid-rollout serves nothing for a while.
    apply_web(
        nodes[0],
        &format!(
            r#"
        [app.web]
        script = "while true; do echo tock from $$; sleep 0.3; done"
        port = {port}
        replicas = 3

        [[app.web.init]]
        command = ["/bin/sleep", "3"]

        [app.web.deploy]
        max_surge = 0
        max_unavailable = 1
        drain_timeout = "0s"
    "#
        ),
    )
    .await;

    let mut fewest = usize::MAX;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let (running, generated) = web_rollout_view(&nodes).await;
        fewest = fewest.min(running.iter().sum());
        let rolled = nodes
            .iter()
            .filter(|node| {
                generated
                    .iter()
                    .any(|id| id.starts_with(&format!("{}/", node.name)))
            })
            .count();
        if rolled == 3 && running == [1, 1, 1] {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the redeploy never reached every node: running {running:?}, new {generated:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        fewest >= 2,
        "a node-by-node rollout keeps two of three replicas serving; saw {fewest}"
    );
    wait_for_released_web(nodes[0], 2).await;
    shutdown.cancel();
}

/// `web` as a host app with `port`, so it runs one replica per node and
/// rolls stop-first, at `version` (#1776). With `slow`, three seconds of
/// init make each node's step of a rollout to it last a while; the other
/// versions start at once, so the test fits its time limit on a busy host.
///
/// `port` comes from [`cluster_support::listening_port`], one of the
/// test's own (#3078).
fn slow_web(version: &str, slow: bool, port: u16) -> String {
    let init = if slow {
        "[[app.web.init]]\n        command = [\"/bin/sleep\", \"3\"]\n"
    } else {
        ""
    };
    format!(
        r#"
        [app.web]
        script = "while true; do echo {version} from $$; sleep 0.3; done"
        port = {port}
        replicas = 3

        {init}
        [app.web.env]
        VERSION = "{version}"

        [app.web.deploy]
        drain_timeout = "0s"
    "#
    )
}

/// What a #1776 cluster test saw of `web` while it rolled.
#[derive(Debug, Default)]
struct WebSeen {
    /// The rollout generations (`-g{n}-`) each node has run.
    generations: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
}

/// Note the rollout generations each node runs now.
async fn note_web_generations(nodes: &[&Node], seen: &mut WebSeen) {
    let (_, generated) = web_rollout_view(nodes).await;
    for id in generated {
        let Some((node, instance)) = id.split_once('/') else {
            continue;
        };
        let Some(generation) = instance
            .split('-')
            .find(|part| part.starts_with('g') && part[1..].parse::<u64>().is_ok())
        else {
            continue;
        };
        seen.generations
            .entry(node.to_string())
            .or_default()
            .insert(generation.to_string());
    }
}

/// Wait until `web`'s rollout of `version` has completed and been
/// released, noting every node's generations meanwhile.
async fn wait_for_web_rollout_of(
    nodes: &[&Node],
    version: &str,
    seen: &mut WebSeen,
) -> reliaburger::meat::deploy_types::AppRollouts {
    // Inside the placement suite's 180 s limit, so a stuck rollout says
    // what it was waiting for.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        note_web_generations(nodes, seen).await;
        for node in nodes {
            let Some(rollouts) = web_rollouts(node).await else {
                continue;
            };
            // `web` rolls stop-first with one unavailable: never two steps
            // at once, a superseded rollout's carried step included.
            if let Some(active) = &rollouts.active {
                assert!(
                    active.in_flight().count() <= 1,
                    "two nodes rolled web at once: {active:#?}"
                );
            }
            let released = rollouts.last_released().and_then(web_version) == Some(version);
            let completed = rollouts.history.last().is_some_and(|ended| {
                ended.outcome == reliaburger::meat::deploy_types::RolloutOutcome::Completed
            });
            if released && completed && rollouts.active.is_none() {
                return rollouts;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "web's rollout of {version} never completed: {:?}",
            web_rollouts(nodes[0]).await
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// #1776: kill the leader in the middle of a rollout. The rollout's steps
/// are in Raft, so the new leader carries on with the same rollout: it
/// finishes, no surviving node rolls twice (one new generation each), and
/// no node is granted a second step it didn't need.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_rollout_finishes_once_through_a_leader_kill() {
    let root = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let ports = [("lk1", base), ("lk2", base + 4), ("lk3", base + 8)];
    let web_port = cluster_support::listening_port();
    let tokens: Vec<CancellationToken> = (0..3).map(|_| root.child_token()).collect();
    let mut nodes: Vec<Option<Node>> = Vec::new();
    for (index, (name, port)) in ports.iter().enumerate() {
        let seeds = if index == 0 {
            vec![]
        } else {
            vec![local(ports[0].1)]
        };
        nodes.push(Some(
            start_labelled_node(name, *port, seeds, &tokens[index], &[]).await,
        ));
    }
    {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let ready = wait_until(Duration::from_secs(30), || {
            live.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await;
        assert!(ready, "no leader elected");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let settled = wait_until(Duration::from_secs(60), || {
            council_membership_settled(&live, 3)
        })
        .await;
        assert!(settled, "the council never settled on three voters");
        apply_web(live[0], &slow_web("v1", false, web_port)).await;
        wait_for_released_web(live[0], 1).await;
    }

    let mut seen = WebSeen::default();
    {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        apply_web(live[0], &slow_web("v2", true, web_port)).await;
        // Mid-rollout: one step finished and the next in flight.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            note_web_generations(&live, &mut seen).await;
            let active = web_rollouts(live[0]).await.and_then(|r| r.active);
            let midway = active.as_ref().is_some_and(|active| {
                active.steps.iter().any(|step| !step.in_flight())
                    && active.in_flight().next().is_some()
            });
            if midway {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the v2 rollout never reached its second step: {active:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let leader_index = nodes
        .iter()
        .flatten()
        .position(|n| *n.thinks_leader.borrow())
        .expect("a leader");
    let (leader_name, leader_port) = ports[leader_index];
    let stopped = nodes[leader_index].take().unwrap();
    tokens[leader_index].cancel();
    if let Some(council) = &stopped.handle.council {
        council.shutdown().await.ok();
    }
    drop(stopped);
    {
        let others: Vec<&Node> = nodes.iter().flatten().collect();
        let elected = wait_until(Duration::from_secs(30), || {
            others.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await;
        assert!(elected, "no new leader after {leader_name} stopped");
    }
    let seeds = if leader_index == 0 {
        vec![]
    } else {
        vec![local(ports[0].1)]
    };
    nodes[leader_index] = Some(
        restart_labelled_node(leader_name, leader_port, seeds, &root.child_token(), &[]).await,
    );

    let live: Vec<&Node> = nodes.iter().flatten().collect();
    let rollouts = wait_for_web_rollout_of(&live, "v2", &mut seen).await;
    // One rollout, never restarted: v1 was the app's first placement, so v2
    // is rollout 1, and it is the only one that ended.
    let ids: Vec<u64> = rollouts.history.iter().map(|ended| ended.id).collect();
    assert_eq!(ids, [1], "the rollout restarted: {:#?}", rollouts.history);
    // The council's summary counts every step it granted and every node it
    // granted one (#3077). Each survivor took one (and rolled once, below).
    // The killed node may take a second: its replica died with it, the
    // leader may drop its placement while it's away, which ends its step,
    // and when it's placed again it takes another. Or it may take none, if
    // it came back with nothing and started v2 as a first placement. So at
    // most one step more than nodes, never two.
    let record = &rollouts.history[0];
    assert!((2..=3).contains(&record.nodes), "{record:#?}");
    assert!(
        record.steps <= u64::from(record.nodes) + 1,
        "a node took more than its steps: {record:#?}"
    );
    for (name, _) in ports.iter().filter(|(name, _)| *name != leader_name) {
        let generations = seen.generations.get(*name).map_or(0, |set| set.len());
        assert_eq!(
            generations, 1,
            "{name} rolled web {generations} times: {seen:?}"
        );
    }

    root.cancel();
    for node in nodes.iter().flatten() {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// #1776: a newer spec applied mid-rollout supersedes it. The old rollout
/// ends `Superseded`, the node mid-step finishes its step, and the app
/// ends at the newer version on every node.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_superseding_deploy_mid_rollout_ends_at_the_newer_version() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let web_port = cluster_support::listening_port();
    let cluster = start_spread_cluster_running(
        "sd",
        cluster_ports.base,
        &shutdown,
        &slow_web("v1", false, web_port),
    )
    .await;
    let nodes: Vec<&Node> = cluster.iter().collect();
    wait_for_released_web(nodes[0], 1).await;

    let mut seen = WebSeen::default();
    apply_web(nodes[0], &slow_web("v2", true, web_port)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        note_web_generations(&nodes, &mut seen).await;
        let active = web_rollouts(nodes[0]).await.and_then(|r| r.active);
        if active.is_some_and(|active| active.in_flight().next().is_some()) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the v2 rollout never granted a step"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    apply_web(nodes[0], &slow_web("v3", false, web_port)).await;
    let rollouts = wait_for_web_rollout_of(&nodes, "v3", &mut seen).await;

    use reliaburger::meat::deploy_types::RolloutOutcome;
    let outcomes: Vec<(u64, RolloutOutcome)> = rollouts
        .history
        .iter()
        .map(|ended| (ended.id, ended.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            (1, RolloutOutcome::Superseded),
            (2, RolloutOutcome::Completed)
        ],
        "{:#?}",
        rollouts.history
    );
    let v3 = rollouts.last_released().cloned().expect("v3 released");
    assert_eq!(web_version(&v3), Some("v3"));
    // The v3 rollout took every node to v3, one step each: the node
    // mid-step when v3 came was carried over and re-targeted, not granted
    // again. Every step of a rollout is to its own version (#3077's
    // summary counts them).
    let fingerprint = reliaburger::meat::deploy_types::rollout_fingerprint(&v3);
    let record = &rollouts.history[1];
    assert_eq!(record.fingerprint, fingerprint);
    assert_eq!((record.steps, record.nodes), (3, 3), "{record:#?}");
    // `relish history` and `relish events` read the same rollouts: the
    // history from the council through any node, the events from every
    // node's ring, where the leader recorded them.
    let view = nodes[1]
        .client
        .deploy_history("web", "default")
        .await
        .expect("history answers");
    let ids: Vec<u64> = view.rollouts.iter().map(|rollout| rollout.id).collect();
    assert_eq!(ids, [1, 2], "{:#?}", view.rollouts);
    let events = nodes[1].client.events(1000).await.expect("events answer");
    let said = |text: &str| {
        events
            .events
            .iter()
            .any(|event| event.message.contains(text))
    };
    assert!(
        said("it supersedes rollout 1") && said("rollout 2 of default/web completed"),
        "the rollout events are missing: {:#?}",
        events.events
    );
    shutdown.cancel();
}

/// `web` at `version`, three replicas with no port, whose exec health check
/// runs the shell `check` (#2951). `exit 1` never passes, so the replicas
/// fail their six-second startup. A check that sleeps a while before it
/// passes keeps each replacement starting for that long.
fn exec_checked_web(version: &str, check: &str) -> String {
    format!(
        r#"
        [app.web]
        script = "while true; do echo {version} from $$; sleep 0.3; done"
        replicas = 3

        [app.web.env]
        VERSION = "{version}"

        [app.web.health]
        protocol = "exec"
        command = ["/bin/sh", "-c", "{check}"]
        interval = 5
        startup_timeout = 6

        [app.web.deploy]
        drain_timeout = "0s"
    "#
    )
}

/// Each `web` instance on `node`: its id, its state word and how often it
/// has restarted.
async fn web_states(node: &Node) -> Vec<(String, String, u32)> {
    node.client
        .status()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|status| status.app_name == "web")
        .map(|status| (status.id, status.state, status.restart_count))
        .collect()
}

/// #2951: a broken first version's replicas never become healthy. The
/// version that fixes it replaces them in place on every node: each node
/// stops its never-healthy replicas before it starts the new ones, so it
/// never needs room for both, and nothing is rolled back or marked failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_fix_for_a_first_version_that_never_became_healthy_replaces_it_in_place() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("ip1", base, vec![], &shutdown).await;
    let n2 = start_node("ip2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("ip3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    let elected = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(elected, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    apply_web(&n1, &exec_checked_web("v1", "exit 1")).await;
    // Every v1 replica started and failed its startup: it was given up, or
    // restarted (a replica without its workload identity yet is restarted,
    // not failed). None ever became healthy.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        let mut states = Vec::new();
        for node in nodes {
            states.extend(web_states(node).await);
        }
        assert!(
            states.iter().all(|(_, state, _)| state != "ready"),
            "a v1 replica became ready: {states:?}"
        );
        let all_failed_once = states
            .iter()
            .all(|(_, state, restarts)| state == "failed" || *restarts > 0);
        if states.len() == 3 && all_failed_once {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "v1's replicas never all failed their startup: {states:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // Each v2 replica takes two seconds to pass its first check: long
    // enough to see a rolled-over v1 replica beside it.
    apply_web(&n1, &exec_checked_web("v2", "sleep 2; exit 0")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let mut ready = 0;
        for node in nodes {
            let states = web_states(node).await;
            // A replacement in place retires the old replicas first: a
            // node never lists a v2 replica beside a v1 one. (The v1
            // replicas may read `stopped` between restarts, so the state
            // doesn't tell a retired one from one waiting to restart.)
            let new = states.iter().any(|(id, _, _)| id.contains("-g"));
            let old_left: Vec<_> = states
                .iter()
                .filter(|(id, _, _)| !id.contains("-g"))
                .collect();
            assert!(
                !new || old_left.is_empty(),
                "{} rolled over its never-healthy replicas: {states:?}",
                node.name
            );
            ready += states
                .iter()
                .filter(|(id, state, _)| id.contains("-g") && state == "ready")
                .count();
        }
        if ready == 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "v2 never ran three ready replicas"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Nothing was rolled back, so no version is marked failed.
    let rollouts = web_rollouts(&n1).await.unwrap_or_default();
    assert!(rollouts.failed.is_none(), "{rollouts:#?}");
    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// #692 (D11-B): a version that fails its health check on the first node
/// is marked `RolloutFailed`. No other node ever gets it, nothing retries
/// it, every replica keeps serving the old version, and a different spec
/// clears the mark. A scale change counts as different (#929): it starts a
/// new rollout of the version, which fails and is marked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn bad_version_in_cluster_becomes_rollout_failed_and_stops_retrying() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let port = cluster_support::listening_port();
    let cluster =
        start_spread_cluster_running("rf", cluster_ports.base, &shutdown, &spread_web(port)).await;
    let nodes: Vec<&Node> = cluster.iter().collect();
    wait_for_released_web(nodes[0], 1).await;

    apply_web(
        nodes[0],
        &format!(
            r#"
        [app.web]
        script = "exec sleep 600"
        port = {port}
        replicas = 3

        [app.web.health]
        path = "/healthz"

        [app.web.deploy]
        health_timeout = "5s"
    "#
        ),
    )
    .await;
    let bad = desired_web(nodes[0]).await.unwrap();

    let mut tried: std::collections::BTreeSet<String> = Default::default();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let failure = loop {
        let (_, generated) = web_rollout_view(&nodes).await;
        tried.extend(generated);
        if let Some(failure) = web_rollouts(nodes[0]).await.and_then(|r| r.failed) {
            break failure;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the failed rollout was never marked RolloutFailed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(
        failure.fingerprint,
        reliaburger::meat::deploy_types::rollout_fingerprint(&bad)
    );

    // Twenty seconds is four of the reconciler's first retry delays.
    let window = tokio::time::Instant::now() + Duration::from_secs(20);
    let before = tried.len();
    while tokio::time::Instant::now() < window {
        let (_, generated) = web_rollout_view(&nodes).await;
        tried.extend(generated);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        tried.len(),
        before,
        "a RolloutFailed spec must not be retried: {tried:?}"
    );
    let tried_on: std::collections::BTreeSet<&str> = tried
        .iter()
        .filter_map(|id| id.split_once('/').map(|(node, _)| node))
        .collect();
    assert!(
        tried_on.len() <= 1,
        "only the first node may try a spec change before it proves healthy: {tried:?}"
    );
    assert_eq!(
        running_web_instances(&nodes).await,
        3,
        "every replica keeps serving the old version"
    );
    // Status, wtf and the dashboard read it from here.
    let desired = nodes[1].client.desired_apps().await.unwrap();
    let web = desired.iter().find(|app| app.app == "web").unwrap();
    assert_eq!(web.rollout_failed.as_ref(), Some(&failure));

    // Re-applying the same spec, as a GitOps re-sync would, keeps the mark.
    let same = reliaburger::config::Config::parse(&format!(
        "[app.web]\nscript = \"exec sleep 600\"\n\
         port = {port}\nreplicas = 3\n[app.web.health]\npath = \"/healthz\"\n\
         [app.web.deploy]\nhealth_timeout = \"5s\"\n",
    ))
    .unwrap();
    assert_eq!(
        same.app.get("web"),
        Some(&bad),
        "the re-apply is the same spec"
    );
    let _ = tokio::time::timeout(Duration::from_secs(15), nodes[0].client.apply(&same)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        web_rollouts(nodes[0]).await.unwrap().failed.is_some(),
        "an identical re-apply must not clear RolloutFailed"
    );

    // #929: a scale change is a different spec. It clears the mark and
    // starts a new rollout of the version, which fails again and is marked
    // again, later.
    // Built from the applied spec, so only `replicas` changes.
    let mut scaled = reliaburger::config::Config::default();
    let mut scaled_web = bad.clone();
    scaled_web.replicas = reliaburger::config::Replicas::Fixed(2);
    scaled.app.insert("web".into(), scaled_web);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while desired_web(nodes[0]).await.map(|spec| spec.replicas)
        != Some(reliaburger::config::Replicas::Fixed(2))
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the council never took the scaled web spec"
        );
        let _ = tokio::time::timeout(Duration::from_secs(15), nodes[0].client.apply(&scaled)).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let before = tried.len();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let again = loop {
        let (_, generated) = web_rollout_view(&nodes).await;
        tried.extend(generated);
        let failed = web_rollouts(nodes[0]).await.and_then(|r| r.failed);
        if let Some(again) = failed.filter(|again| again.at_unix_ms > failure.at_unix_ms) {
            break again;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "a scale change never started a new rollout that failed again: {tried:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(again.fingerprint, failure.fingerprint);
    assert!(
        tried.len() > before,
        "the scale change's rollout started a new instance of the version: {tried:?}"
    );

    // A fixed spec clears it and rolls out everywhere.
    apply_web(
        nodes[0],
        &format!(
            r#"
        [app.web]
        script = "while true; do echo fixed from $$; sleep 0.3; done"
        port = {port}
        replicas = 3
    "#
        ),
    )
    .await;
    assert!(
        web_rollouts(nodes[0]).await.unwrap().failed.is_none(),
        "a different spec clears RolloutFailed"
    );
    wait_for_released_web(nodes[0], 2).await;
    shutdown.cancel();
}

/// #692: deploy history lived only in each node's memory, so once every
/// node had restarted (an upgrade, say) `relish rollback` had nothing to
/// go back to and answered 404. The council now keeps the specs that
/// rolled out everywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn rollback_works_after_every_node_restarts() {
    let root = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let ports = [("rr1", base), ("rr2", base + 4), ("rr3", base + 8)];
    let mut tokens: Vec<CancellationToken> = (0..3).map(|_| root.child_token()).collect();
    let mut nodes: Vec<Option<Node>> = Vec::new();
    for (index, (name, port)) in ports.iter().enumerate() {
        let seeds = if index == 0 {
            vec![]
        } else {
            vec![local(ports[0].1)]
        };
        nodes.push(Some(
            labelled_node(name, *port, seeds, &tokens[index], &[], false).await,
        ));
    }
    {
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let ready = wait_until(Duration::from_secs(30), || {
            live.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await;
        assert!(ready, "no leader elected");
        tokio::time::sleep(Duration::from_secs(3)).await;
        roll_web_out(&live, "v1").await;
        wait_for_released_web(live[0], 1).await;
        roll_web_out(&live, "v2").await;
        wait_for_released_web(live[0], 2).await;
    }

    // Restart every node in turn, on its own data directory, the way an
    // upgrade does. Each one's in-memory deploy history goes with it.
    for index in 0..ports.len() {
        let (name, port) = ports[index];
        let stopped = nodes[index].take().unwrap();
        tokens[index].cancel();
        if let Some(council) = &stopped.handle.council {
            council.shutdown().await.ok();
        }
        drop(stopped);
        let seed = ports[(index + 1) % ports.len()].1;
        // Like a real restart, the old process is gone (its Raft store
        // released) before the new one starts.
        {
            let observer = nodes[(index + 1) % ports.len()].as_ref().unwrap();
            let left = wait_until(Duration::from_secs(20), || {
                peer_state(observer, name) != Some(reliaburger::mustard::state::NodeState::Alive)
            })
            .await;
            assert!(left, "{name} never left gossip");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        tokens[index] = root.child_token();
        nodes[index] =
            Some(labelled_node(name, port, vec![local(seed)], &tokens[index], &[], true).await);
        let live: Vec<&Node> = nodes.iter().flatten().collect();
        let settled = wait_until(Duration::from_secs(60), || {
            live.iter().filter(|n| *n.thinks_leader.borrow()).count() == 1
        })
        .await;
        assert!(settled, "no leader after restarting {name}");
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    let live: Vec<&Node> = nodes.iter().flatten().collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        match tokio::time::timeout(
            Duration::from_secs(30),
            live[0].client.rollback("web", "default"),
        )
        .await
        .expect("rollback did not hang")
        {
            Ok(()) => break,
            Err(reliaburger::relish::RelishError::ApiError { status: 503, .. })
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(error) => panic!("rollback after every node restarted: {error}"),
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let spec = desired_web(live[0]).await.expect("web is still desired");
        if web_version(&spec) == Some("v1") {
            assert_eq!(spec.replicas, reliaburger::config::Replicas::Fixed(2));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the rollback never restored v1: {:?}",
            spec.image
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    root.cancel();
    for node in nodes.iter().flatten() {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// The nodes the council places `web` on, as `node` sees desired state.
async fn web_placements(node: &Node) -> Vec<String> {
    let Some(council) = &node.handle.council else {
        return Vec::new();
    };
    council
        .desired_state()
        .await
        .scheduling
        .get(&reliaburger::meat::AppId::new("web", "default"))
        .map(|placements| placements.iter().map(|p| p.node_id.0.clone()).collect())
        .unwrap_or_default()
}

/// #702, D28: a worker's agent stops, so its reports stop, but gossip still
/// lists it alive. For the stale-node grace its replica stays placed there:
/// the reporter may only be wedged, with the replica still serving. After
/// the grace the leader moves it to a survivor.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn replicas_move_off_a_node_whose_reports_stopped_after_the_grace() {
    const STALE_SECS: u64 = 3;
    const GRACE: Duration = Duration::from_secs(15);

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let start = |index: u16| {
        let shutdown = shutdown.child_token();
        async move {
            let seeds = if index == 0 {
                vec![]
            } else {
                vec![local(base)]
            };
            let setup = NodeSetup {
                stale_report_timeout_secs: STALE_SECS,
                stale_node_grace: Some(GRACE),
                ..NodeSetup::default()
            };
            start_node_with(
                &format!("sg{}", index + 1),
                base + index * PORTS_PER_NODE,
                seeds,
                &shutdown,
                None,
                setup,
            )
            .await
        }
    };
    let nodes = [start(0).await, start(1).await, start(2).await];
    let all: Vec<&Node> = nodes.iter().collect();
    let elected = wait_until(Duration::from_secs(30), || {
        all.iter().any(|node| *node.thinks_leader.borrow())
    })
    .await;
    assert!(elected, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let config = reliaburger::config::Config::parse(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 3
    "#,
    )
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_apply: Option<tokio::time::Instant> = None;
    while nodes_running_web(&all).await < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "web never spread one replica per node"
        );
        if last_apply.is_none_or(|at| at.elapsed() >= Duration::from_secs(8)) {
            let _ =
                tokio::time::timeout(Duration::from_secs(15), nodes[0].client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let target = nodes
        .iter()
        .find(|node| !*node.thinks_leader.borrow())
        .expect("a worker exists");
    let observer = nodes
        .iter()
        .find(|node| node.name != target.name)
        .expect("a survivor exists");
    assert!(web_placements(observer).await.contains(&target.name));

    // Stop only the agent: gossip and Raft carry on, the reports don't.
    target._wired.agent_shutdown.cancel();
    let stopped = tokio::time::Instant::now();

    // Within the grace the replica stays placed on the silent node.
    let hold_until = stopped + Duration::from_secs(STALE_SECS) + GRACE - Duration::from_secs(3);
    while tokio::time::Instant::now() < hold_until {
        let placed = web_placements(observer).await;
        assert!(
            placed.contains(&target.name),
            "{} lost its replica {}s into the grace: {placed:?}",
            target.name,
            stopped.elapsed().as_secs()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // After it, the replica moves and three run on the survivors.
    let survivors: Vec<&Node> = nodes
        .iter()
        .filter(|node| node.name != target.name)
        .collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let placed = web_placements(observer).await;
        let moved = placed.len() == 3 && !placed.contains(&target.name);
        if moved && running_web_instances(&survivors).await >= 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the replica never left {} after the grace: placed {placed:?}",
            target.name
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    shutdown.cancel();
}

/// The running instances of `app` on `nodes`, as `node/id`.
async fn running_instances(nodes: &[&Node], app: &str) -> Vec<String> {
    let mut found = Vec::new();
    for node in nodes {
        if let Ok(statuses) = node.client.status().await {
            found.extend(
                statuses
                    .iter()
                    .filter(|s| s.app_name == app && s.is_ready())
                    .map(|s| format!("{}/{}", node.name, s.id)),
            );
        }
    }
    found.sort();
    found
}

/// A manifest file for `relish apply --wait`.
fn manifest(
    toml: &str,
) -> (
    tempfile::NamedTempFile,
    reliaburger::relish::manifest::ManifestSource,
) {
    use std::io::Write as _;
    let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
    file.write_all(toml.as_bytes()).unwrap();
    let source = reliaburger::relish::manifest::ManifestSource::File(file.path().to_path_buf());
    (file, source)
}

/// `relish apply --wait` through `client`, asked again while the node
/// answers 503 because it doesn't know the leader yet: a follower learns
/// the leader's API through gossip a moment after the election. An apply
/// is idempotent, so asking again changes nothing.
async fn apply_and_wait_once_routed(
    source: &reliaburger::relish::manifest::ManifestSource,
    timeout: Duration,
    poll: Duration,
    client: &BunClient,
) -> reliaburger::relish::apply_wait::ApplyWaitData {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match reliaburger::relish::apply_wait::apply_and_wait(
            source,
            reliaburger::relish::OutputFormat::Json,
            Some(timeout),
            poll,
            client,
        )
        .await
        {
            Ok(data) => return data,
            Err(reliaburger::relish::RelishError::ApiError { status: 503, body })
                if tokio::time::Instant::now() < deadline =>
            {
                eprintln!("apply answered 503 ({body}); asking again");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(error) => panic!("apply --wait failed: {error}"),
        }
    }
}

/// #2240: `relish apply --wait` returns only once every app in the file
/// runs all its replicas; an update only once the new spec replaced the old
/// one's instances; and a file with an app no node can take times out,
/// naming that app and the scheduler's reason while the others are ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn apply_wait_returns_once_the_apps_run_and_names_what_never_does() {
    use reliaburger::relish::apply_wait;

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("w1", base, vec![], &shutdown).await;
    let n2 = start_node("w2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("w3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(30), || {
            nodes.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await,
        "no leader elected"
    );
    tokio::time::sleep(Duration::from_secs(3)).await; // let reports land
    // Through a follower, so the apply and both leader reads (desired
    // apps and rollouts) are forwarded.
    let follower = nodes
        .iter()
        .find(|n| !*n.thinks_leader.borrow())
        .expect("a follower");
    let poll = Duration::from_millis(250);

    // Two apps in one file: the wait covers both.
    let (_first, source) = manifest(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 3

        [app.worker]
        script = "exec sleep 600"
        replicas = 1
    "#,
    );
    let data =
        apply_and_wait_once_routed(&source, Duration::from_secs(90), poll, &follower.client).await;
    assert!(data.ready, "{data:#?}");
    assert_eq!(apply_wait::exit_code(&data), 0);
    // Ready means running, there and then.
    let web_v1 = running_instances(&nodes, "web").await;
    assert_eq!(web_v1.len(), 3, "{web_v1:?}");
    assert_eq!(running_instances(&nodes, "worker").await.len(), 1);
    assert!(
        data.apps.iter().all(|app| app.rolled_out == Some(true)),
        "{data:#?}"
    );

    // An update: every v1 instance still runs when the apply returns, so
    // the wait has to see the new spec roll out.
    let (_second, source) = manifest(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 3
        env = { VERSION = "2" }

        [app.worker]
        script = "exec sleep 600"
        replicas = 1
    "#,
    );
    let data =
        apply_and_wait_once_routed(&source, Duration::from_secs(120), poll, &follower.client).await;
    assert!(data.ready, "{data:#?}");
    let web_v2 = running_instances(&nodes, "web").await;
    assert_eq!(web_v2.len(), 3, "{web_v2:?}");
    assert!(
        web_v2.iter().all(|instance| !web_v1.contains(instance)),
        "the wait returned while v1 still served: v1 {web_v1:?}, now {web_v2:?}"
    );

    // No node carries the label `nowhere` asks for: it times out, named,
    // with the scheduler's reason, and the rest are ready.
    let (_third, source) = manifest(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 3
        env = { VERSION = "2" }

        [app.nowhere]
        script = "exec sleep 600"
        replicas = 1

        [app.nowhere.placement]
        required = ["zone=nowhere"]
    "#,
    );
    let started = tokio::time::Instant::now();
    let data =
        apply_and_wait_once_routed(&source, Duration::from_secs(8), poll, &follower.client).await;
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the wait outlived its timeout"
    );
    assert!(!data.ready, "{data:#?}");
    assert!(!data.gave_up);
    assert_eq!(
        apply_wait::exit_code(&data),
        apply_wait::NOT_READY_EXIT_CODE
    );
    let web = data.apps.iter().find(|app| app.app == "web").unwrap();
    assert!(web.ready, "{data:#?}");
    let nowhere = data.apps.iter().find(|app| app.app == "nowhere").unwrap();
    assert!(!nowhere.ready);
    let reason = nowhere.reason.as_deref().unwrap_or_default();
    assert!(reason.starts_with("unschedulable: "), "{data:#?}");
    let rendered = apply_wait::render(&data);
    assert!(
        rendered.contains("not ready after 8s: 1 of 2 app(s)"),
        "{rendered}"
    );
    assert!(rendered.contains("relish apps nowhere"), "{rendered}");

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// Answer HTTP requests on `listener` until the test ends: 200 for `/`, 404
/// for any other path, noting when the first 404 went out.
async fn answer_only_the_root(
    listener: tokio::net::TcpListener,
    first_miss: std::sync::Arc<std::sync::OnceLock<tokio::time::Instant>>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    while let Ok((mut socket, _)) = listener.accept().await {
        let mut request = [0; 1024];
        let Ok(read @ 1..) = socket.read(&mut request).await else {
            continue;
        };
        let status = if request[..read].starts_with(b"GET / ") {
            "200 OK"
        } else {
            first_miss.get_or_init(tokio::time::Instant::now);
            "404 Not Found"
        };
        let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = socket.write_all(answer.as_bytes()).await;
    }
}

/// #3375: a wrong health path is named, with the node and the answer, while
/// `relish apply --wait` still waits: on a first deploy, and on a replacement while the old version serves. With `[deploy]
/// max_failed_probes` the rollout ends long before its `health_timeout`.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn apply_wait_names_a_wrong_health_path_while_it_waits() {
    use reliaburger::relish::apply_wait;
    use reliaburger::relish::failing_checks::FailingCheck;

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("h1", base, vec![], &shutdown).await;
    let n2 = start_node("h2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("h3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(30), || {
            nodes.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await,
        "no leader elected"
    );
    tokio::time::sleep(Duration::from_secs(3)).await; // let reports land
    let follower = nodes
        .iter()
        .find(|n| !*n.thinks_leader.borrow())
        .expect("a follower");
    let poll = Duration::from_millis(250);

    // The test answers the probes, so the instances only have to run. The
    // app has no `port`: a host app with one rolls stop-first.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let web = |path: &str, version: u32, deploy: &str| {
        manifest(&format!(
            r#"
            [app.web]
            script = "exec sleep 600"
            env = {{ VERSION = "{version}" }}
            [app.web.health]
            port = {port}
            path = "{path}"
            interval = 1
            [app.web.deploy]
            health_timeout = "40s"
            {deploy}
        "#
        ))
    };
    let first_miss = std::sync::Arc::new(std::sync::OnceLock::new());
    tokio::spawn(answer_only_the_root(
        listener,
        std::sync::Arc::clone(&first_miss),
    ));
    // These nodes keep no log store, so the log lines are tested elsewhere
    // (`a_failing_checks_log_lines_come_from_its_own_node_through_the_relay`).
    let named = |check: &FailingCheck| {
        assert_eq!(check.check, format!("http port {port} path /healthz"));
        assert_eq!(check.reason, "404");
    };

    // A first deploy: timed out, still starting, and named. How soon it was
    // named is measured beside the wait, on the same view of the cluster.
    let (_first, source) = web("/healthz", 1, "");
    let seen_at = async {
        let targets = apply_wait::targets(
            &reliaburger::config::Config::parse("[app.web]\nscript = \"true\"").unwrap(),
        );
        loop {
            if let Ok(observation) = apply_wait::observe(&follower.client).await
                && apply_wait::assess(&targets, &observation)[0].failing_count > 0
            {
                return tokio::time::Instant::now();
            }
            tokio::time::sleep(poll).await;
        }
    };
    let (data, seen_at) = tokio::join!(
        apply_and_wait_once_routed(&source, Duration::from_secs(20), poll, &follower.client),
        async { tokio::time::timeout(Duration::from_secs(60), seen_at).await }
    );
    let named_after = seen_at.expect("never named") - *first_miss.get().unwrap();
    eprintln!("named {named_after:?} after the first failed probe");
    // Two seconds is the goal; the rest is for a loaded test machine.
    assert!(named_after < Duration::from_secs(6), "{named_after:?}");
    assert!(!data.ready && !data.gave_up, "{data:#?}");
    assert_eq!(data.apps[0].failing_count, 1, "{data:#?}");
    let check = &data.apps[0].failing[0];
    assert!(check.current, "{data:#?}");
    named(check);
    assert!(!data.apps[0].phase.contains("failed"), "{data:#?}");

    // The right path: ready, and nothing is failing any more.
    let (_second, source) = web("/", 2, "");
    let data =
        apply_and_wait_once_routed(&source, Duration::from_secs(90), poll, &follower.client).await;
    assert!(data.ready, "{data:#?}");
    assert_eq!(data.apps[0].failing, []);
    let serving = running_instances(&nodes, "web").await;
    assert_eq!(serving.len(), 1);

    // A replacement with the wrong path again: it's named, and the rollout
    // fails after five probes in a row, not at 40 s. The old one serves on.
    let (_third, source) = web("/healthz", 3, "max_failed_probes = 5");
    let started = tokio::time::Instant::now();
    let data =
        apply_and_wait_once_routed(&source, Duration::from_secs(90), poll, &follower.client).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(35), "took {took:?}: {data:#?}");
    assert!(!data.ready && data.gave_up, "{data:#?}");
    let check = data.apps[0].failing.first().expect("the last check seen");
    assert!(!check.current, "{data:#?}");
    named(check);
    assert_eq!(check.max_failed_probes, Some(5));
    let reason = data.apps[0].reason.as_deref().unwrap_or_default();
    assert!(reason.contains("5 times in a row"), "{reason}");
    assert_eq!(running_instances(&nodes, "web").await, serving);

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// #3444: a process that exits before it's ready isn't a slow starter. A new
/// version that exits rolls back in seconds, not after the implicit TCP
/// check's five minutes, and an app's first version restarts with the usual
/// backoff. `relish apply --wait`, `relish apps` and `relish wtf` each say
/// that it exited and with which code.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn an_app_that_exits_while_starting_says_so_everywhere() {
    use reliaburger::relish::{apps_cmd, wtf};

    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let n1 = start_node("x1", cluster_ports.base, vec![], &shutdown).await;
    let nodes = [&n1];
    assert!(
        wait_until(Duration::from_secs(30), || *n1.thinks_leader.borrow()).await,
        "no leader elected"
    );
    tokio::time::sleep(Duration::from_secs(3)).await; // let reports land
    let poll = Duration::from_millis(250);
    // Ports nothing listens on, held so nothing else takes them.
    let held: Vec<tokio::net::TcpSocket> = (0..2)
        .map(|_| {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            socket
        })
        .collect();
    let port = |index: usize| held[index].local_addr().unwrap().port();
    let report = async || {
        let inputs = wtf::collect(&n1.client, None).await.unwrap();
        wtf::diagnose(&inputs)
    };

    // A version that runs, then one that exits three seconds in. It declares
    // a port and no `[health]`, so its deploy would wait five minutes for it.
    let (_first, source) = manifest("[app.web]\nscript = \"exec sleep 600\"\n");
    let data = apply_and_wait_once_routed(&source, Duration::from_secs(60), poll, &n1.client).await;
    assert!(data.ready, "{data:#?}");
    let (_second, source) = manifest(&format!(
        "[app.web]\nscript = \"sleep 3; exit 7\"\nport = {}\n",
        port(0)
    ));
    let started = tokio::time::Instant::now();
    let data = apply_and_wait_once_routed(&source, Duration::from_secs(90), poll, &n1.client).await;
    let took = started.elapsed();
    eprintln!("rolled back in {took:?}");
    assert!(data.gave_up && took < Duration::from_secs(45), "{data:#?}");
    let app = &data.apps[0];
    let reason = app.reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("exited with code 7") && reason.contains("rolled back"),
        "{reason}"
    );
    for check in &app.failing {
        assert_eq!(check.reason, "exited with code 7", "{data:#?}");
    }
    let found = report().await;
    let failed = found
        .warnings
        .iter()
        .find(|finding| finding.id == "rollout-failed")
        .unwrap_or_else(|| panic!("no rollout-failed finding: {found:#?}"));
    assert!(
        failed.details[0].contains("exited with code 7"),
        "{failed:#?}"
    );
    assert_eq!(
        running_instances(&nodes, "web").await.len(),
        1,
        "the version that served is back"
    );

    // An app's first version that exits has nothing to go back to.
    let (_third, source) = manifest(&format!(
        "[app.first]\nscript = \"sleep 1; exit 7\"\nport = {}\n",
        port(1)
    ));
    let data = apply_and_wait_once_routed(&source, Duration::from_secs(20), poll, &n1.client).await;
    assert!(!data.ready && !data.gave_up, "{data:#?}");
    let app = &data.apps[0];
    assert!(app.phase.contains("exited with code 7"), "{data:#?}");
    assert!(
        app.reason
            .as_deref()
            .is_some_and(|why| why.contains("exited with code 7")),
        "{data:#?}"
    );
    for check in &app.failing {
        assert_eq!(check.reason, "exited with code 7", "{data:#?}");
    }
    let desired = n1.client.desired_apps().await.unwrap();
    let instances = apps_cmd::collect_instances(&n1.client).await.unwrap();
    let rows = apps_cmd::rollup(&desired, &instances);
    let first = rows.iter().find(|row| row.app == "first").unwrap();
    assert!(first.restarts >= 3, "{first:?}");
    assert!(
        first
            .reason
            .as_deref()
            .is_some_and(|why| why.contains("exited with code 7")),
        "{first:?}"
    );
    let found = report().await;
    let crashing = found
        .critical
        .iter()
        .find(|finding| finding.id == "crashloop")
        .unwrap_or_else(|| panic!("no crashloop finding: {found:#?}"));
    assert!(
        crashing
            .correlated_events
            .iter()
            .any(|event| event.message.contains("after it exited with code 7")),
        "{crashing:#?}"
    );

    shutdown.cancel();
    if let Some(council) = &n1.handle.council {
        council.shutdown().await.ok();
    }
}

/// #2570: when `relish apply --wait` says a service is ready, every node
/// already routes its clients to every replica. Seen on a 0.3.3 quickstart:
/// a Redis `queue` and a worker connecting to `queue:6379` failed with
/// "Operation not permitted" for about 4 s past the ready report, because
/// the wait counted instances running on their own nodes, and the other
/// nodes' connect hooks had no backend until the leader's next endpoint
/// catalogue reached them. Each node's `/v1/resolve` is the view its
/// connect hook was given, so the test reads it straight after the wait
/// returns, without polling.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn apply_wait_returns_only_once_every_node_routes_to_the_service() {
    let shutdown = CancellationToken::new();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("r1", base, vec![], &shutdown).await;
    let n2 = start_node("r2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("r3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(30), || {
            nodes.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await,
        "no leader elected"
    );
    tokio::time::sleep(Duration::from_secs(3)).await; // let reports land
    let follower = nodes
        .iter()
        .find(|n| !*n.thinks_leader.borrow())
        .expect("a follower");
    let poll = Duration::from_millis(250);

    // Three rounds, each a fresh service, so one lucky catalogue timing
    // can't pass the test alone. Each round's queue is a host app on its
    // own port: two host apps can't share one on a node (#2601).
    for round in 0..3 {
        let queue = format!("queue{round}");
        // The queue listens on a port of its own, so its implicit TCP check
        // passes (#634).
        let port = cluster_support::listening_port();
        let (_file, source) = manifest(&format!(
            r#"
            [app.{queue}]
            script = "exec sleep 600"
            replicas = 2
            port = {port}

            [app.worker{round}]
            script = "exec sleep 600"
            replicas = 3
        "#
        ));
        let data =
            apply_and_wait_once_routed(&source, Duration::from_secs(90), poll, &follower.client)
                .await;
        assert!(data.ready, "{data:#?}");
        let mut views = Vec::new();
        for node in nodes {
            let view = node
                .client
                .resolve_all()
                .await
                .unwrap_or_else(|error| panic!("{} didn't resolve: {error}", node.name));
            let healthy = view
                .iter()
                .find(|entry| entry.app_name == queue)
                .map_or(0, |entry| entry.healthy_backends);
            views.push((node.name.clone(), healthy));
        }
        assert!(
            views.iter().all(|(_, healthy)| *healthy == 2),
            "round {round}: --wait said {queue} was ready while a node routed to fewer than \
             its 2 replicas: {views:?}"
        );
        let app = data.apps.iter().find(|app| app.app == queue).unwrap();
        assert_eq!(app.routable, Some(true), "{data:#?}");
        // A worker serves no port, so there's nothing to route to it.
        let worker = data
            .apps
            .iter()
            .find(|app| app.app == format!("worker{round}"))
            .unwrap();
        assert_eq!(worker.routable, None, "{data:#?}");
    }

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}

/// #2859: one-replica apps that state no CPU or memory request went to the
/// same node, because a zero request never made it look fuller. Placement
/// prefers the emptiest node and scores such apps at a nominal request, so
/// six of them spread over three equal nodes.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn request_less_apps_spread_over_the_cluster() {
    const APPS: [&str; 6] = ["fleet0", "fleet1", "fleet2", "fleet3", "fleet4", "fleet5"];
    let shutdown = CancellationToken::new();

    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("s1", base, vec![], &shutdown).await;
    let n2 = start_node("s2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("s3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];

    let ready = wait_until(Duration::from_secs(30), || {
        nodes.iter().any(|n| *n.thinks_leader.borrow())
    })
    .await;
    assert!(ready, "no leader elected");
    tokio::time::sleep(Duration::from_secs(3)).await; // let reports land

    let toml: String = APPS
        .iter()
        .map(|app| format!("[app.{app}]\nscript = \"exec sleep 600\"\n"))
        .collect();
    let config = reliaburger::config::Config::parse(&toml).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_apply: Option<tokio::time::Instant> = None;
    let mut placed: Vec<Vec<String>> = Vec::new();
    while tokio::time::Instant::now() < deadline {
        placed.clear();
        for app in APPS {
            placed.push(nodes_with_live(&nodes, app).await);
        }
        if placed.iter().all(|live| live.len() == 1) {
            break;
        }
        if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            let _ = tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config)).await;
            last_apply = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        placed.iter().all(|live| live.len() == 1),
        "every app should run one instance: {placed:?}"
    );

    let mut per_node: std::collections::BTreeMap<&str, usize> = Default::default();
    for live in &placed {
        *per_node.entry(live[0].as_str()).or_default() += 1;
    }
    assert_eq!(
        per_node.len(),
        3,
        "six apps should use all three nodes: {per_node:?}"
    );
    assert!(
        per_node.values().all(|&n| n <= 3),
        "no node should take more than half: {per_node:?}"
    );

    shutdown.cancel();
    for node in nodes {
        if let Some(council) = &node.handle.council {
            council.shutdown().await.ok();
        }
    }
}

/// #631: a follower asks for the resilience assessment and the leader's
/// scheduler answers it, from real placements and reported capacity. Three
/// replicas on three nodes survive any one; one replica doesn't. Asking
/// moves nothing: the placements are the same before and after.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "slow multi-node placement acceptance; run with make test-cluster"]
async fn a_follower_answers_what_losing_each_node_would_do() {
    use reliaburger::cluster::resilience::{Goal, Serving, Verdict};

    let shutdown = CancellationToken::new();
    let started = tokio::time::Instant::now();
    let cluster_ports = lease_cluster_ports();
    let base = cluster_ports.base;
    let n1 = start_node("r1", base, vec![], &shutdown).await;
    let n2 = start_node("r2", base + 4, vec![local(base)], &shutdown).await;
    let n3 = start_node("r3", base + 8, vec![local(base)], &shutdown).await;
    let nodes = [&n1, &n2, &n3];
    assert!(
        wait_until(Duration::from_secs(30), || {
            nodes.iter().any(|n| *n.thinks_leader.borrow())
        })
        .await,
        "no leader elected"
    );

    // The leader places an app as soon as it's applied, on the nodes it has
    // heard from: before the others join, that's itself, three times over.
    for node in nodes {
        assert!(
            leader_hears_from(&nodes, &node.name, started).await,
            "the leader never heard from {}",
            node.name
        );
    }

    let config = reliaburger::config::Config::parse(
        r#"
        [app.web]
        script = "exec sleep 600"
        replicas = 3

        [app.web.placement]
        survive_node_loss = true

        [app.solo]
        script = "exec sleep 600"

        [app.solo.placement]
        survive_node_loss = true
    "#,
    )
    .unwrap();
    let placements = |desired: &reliaburger::council::types::DesiredState| {
        let mut placed: Vec<(String, String, u32)> = desired
            .scheduling
            .iter()
            .flat_map(|(app, placements)| {
                placements
                    .iter()
                    .map(move |p| (app.name.clone(), p.node_id.0.clone(), p.ordinal))
            })
            .collect();
        placed.sort();
        placed
    };
    let council = n1.handle.council.clone().expect("a council");

    // Apply until web is placed on all three nodes and solo on one, then
    // ask a follower until the leader can answer with every node fresh.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut last_apply: Option<tokio::time::Instant> = None;
    let mut last = String::new();
    let assessment = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no assessment of web on three nodes; last: {last}"
        );
        let desired = council.desired_state().await;
        let placed = placements(&desired);
        if placed.len() < 4 {
            if last_apply.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
                let _ =
                    tokio::time::timeout(Duration::from_secs(15), n1.client.apply(&config)).await;
                last_apply = Some(tokio::time::Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        let follower = nodes
            .iter()
            .find(|n| !*n.thinks_leader.borrow())
            .expect("a follower");
        match follower.client.resilience().await {
            Ok(assessment)
                if assessment.unknown.is_none()
                    && assessment
                        .apps
                        .iter()
                        .any(|app| app.app.name == "web" && app.nodes.len() == 3) =>
            {
                let after = placements(&council.desired_state().await);
                assert_eq!(placed, after, "asking for an assessment moved a replica");
                break assessment;
            }
            Ok(assessment) => last = format!("{assessment:?}"),
            Err(error) => last = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };

    let web = assessment
        .apps
        .iter()
        .find(|app| app.app.name == "web")
        .unwrap();
    assert_eq!(web.losses.len(), 3, "{web:?}");
    for outcome in &web.losses {
        assert_eq!(
            outcome.serving,
            Serving::Keeps { replicas: 2 },
            "{outcome:?}"
        );
    }
    let solo = assessment
        .apps
        .iter()
        .find(|app| app.app.name == "solo")
        .unwrap();
    assert_eq!(solo.losses.len(), 1, "{solo:?}");
    assert_eq!(solo.losses[0].serving, Serving::Stops);
    assert_eq!(solo.goals[0].goal, Goal::SurviveNodeLoss);
    assert!(
        matches!(solo.goals[0].verdict, Verdict::NotMet { .. }),
        "{solo:?}"
    );
    // Whether web's goal holds depends on the council: with one or two
    // voters, losing one means nothing can be rescheduled.
    let council_at_risk = !assessment.council.critical_voters().is_empty();
    assert_eq!(
        web.goals[0].verdict == Verdict::Met,
        !council_at_risk,
        "{web:?} with council {:?}",
        assessment.council
    );

    shutdown.cancel();
    for n in nodes {
        if let Some(c) = &n.handle.council {
            c.shutdown().await.ok();
        }
    }
}
