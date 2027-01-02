//! Shared start-up and wait helpers for the multi-node cluster tests.
//!
//! Three families live here, each copied across several test binaries
//! before this module existed:
//!
//! - small helpers: [`local`], [`cluster_tests_enabled`] and the polling
//!   [`wait_until`];
//! - an in-memory council fixture (five `CouncilNode`s on an
//!   `InMemoryRaftRouter`, three voters and two spares) and the leader waits
//!   that go with it;
//! - [`start_wired_node`], the same subsystems `bun --cluster` starts
//!   (gossip, Raft, reporting, a real `BunAgent` on `ProcessGrill` posing as
//!   a container runtime ([`host_containers::HostContainers`]), the HTTP
//!   API, the leader scheduler and the placement reconciler), on one host
//!   with per-node port blocks.
//!
//! Included with `#[path = "support/cluster.rs"] mod cluster_support;` (or
//! `"../support/cluster.rs"` from `tests/suite/main.rs`).
//!
//! Every test binary compiles its own copy of this module and uses only part
//! of it, so the module allows dead code rather than making each consumer
//! silence the helpers it doesn't need.
#![allow(dead_code)]

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use reliaburger::bun::agent::{AgentCommand, BunAgent, PartitionBlocklists};
use reliaburger::bun::api::{self, KnownMembers, NodeMembershipInfo, RosterMember};
use reliaburger::cluster::identity::raft_id_from_name;
use reliaburger::cluster::orchestrate::{spawn_leader_scheduler, spawn_placement_reconciler};
use reliaburger::cluster::runtime::{self, ClusterParams, CouncilReconcilerConfig};
use reliaburger::config::node::{ReconstructionSection, ReportingTreeSection};
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use reliaburger::council::node::CouncilNode;
use reliaburger::council::selection::CouncilSelectionConfig;
use reliaburger::council::state_machine::CouncilStateMachine;
use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo};
use reliaburger::grill::port::PortAllocator;
use reliaburger::mayo::rollup_store::RollupStore;
use reliaburger::meat::NodeId;
use reliaburger::mustard::directory::NodeDirectory;
use reliaburger::mustard::membership::MembershipSnapshot;
use reliaburger::mustard::state::NodeState;
use reliaburger::reporting::aggregator::AggregatedState;
use reliaburger::sesame::auth::TokenStore;
use reliaburger::sesame::types::ApiToken;

#[path = "host_containers.rs"]
pub(crate) mod host_containers;
#[path = "task_harness.rs"]
pub(crate) mod task_harness;
use task_harness::TestTasks;

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// A loopback socket address on `port`.
pub fn local(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Whether the heavy cluster suite is enabled.
pub fn cluster_tests_enabled() -> bool {
    std::env::var("RELIABURGER_CLUSTER_TESTS").is_ok()
}

/// How often a wired node reports to the leader, rather than every 5 s.
const REPORT_INTERVAL_SECS: u64 = 1;

/// Poll `cond` every `poll` until it returns true or `timeout` elapses.
///
/// Checks once more after the deadline, so a condition that became true
/// during the last sleep still counts. Each binary passes its own interval:
/// the in-memory council tests poll every 50 ms to catch sub-second
/// hysteresis windows, the wired-node suites poll more gently.
pub async fn wait_until(timeout: Duration, poll: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(poll).await;
    }
}

/// The first leader any of `nodes` knows about, polling every 50 ms until
/// `timeout` elapses.
pub async fn wait_for_leader<N: Borrow<CouncilNode>>(
    nodes: &[N],
    timeout: Duration,
) -> Option<u64> {
    let start = tokio::time::Instant::now();
    loop {
        for node in nodes {
            if let Some(leader) = node.borrow().current_leader().await {
                return Some(leader);
            }
        }
        if start.elapsed() > timeout {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until `node`, a council that has just initialised itself as its
/// only voter, leads. That takes milliseconds, but a busy host can stretch
/// it, so the bound is a minute and only catches a council that never
/// elects (#2955). Missing it panics here, rather than surfacing later as a
/// confusing refused write.
pub async fn wait_until_leading(node: &CouncilNode) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !node.is_leader().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the single-voter council never became leader"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ---------------------------------------------------------------------------
// In-memory council fixture
// ---------------------------------------------------------------------------

/// Names of the five in-memory council nodes.
pub const NAMES: [&str; 5] = ["node-1", "node-2", "node-3", "node-4", "node-5"];

/// Raft id of in-memory node `index`.
pub fn rid(index: usize) -> u64 {
    raft_id_from_name(NAMES[index])
}

/// Gossip address of in-memory node `index`.
pub fn gossip_addr(index: usize) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9443 + 2 * index as u16))
}

/// Council membership info of in-memory node `index`.
pub fn node_info(index: usize) -> CouncilNodeInfo {
    // Raft address = gossip address + a port offset of 1.
    CouncilNodeInfo::new(
        SocketAddr::from(([127, 0, 0, 1], 9444 + 2 * index as u16)),
        NAMES[index].to_string(),
    )
}

/// A gossip view of node `index`: alive, warm (backdated `first_seen` so the
/// candidate alive window is already satisfied at test start).
pub fn member(index: usize, now: Instant) -> MembershipSnapshot {
    MembershipSnapshot {
        node_id: NodeId::new(NAMES[index]),
        address: gossip_addr(index),
        state: NodeState::Alive,
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: BTreeMap::new().into(),
        // node-4 older than node-5 so replacement selection is deterministic.
        first_seen: now - Duration::from_secs(700 - index as u64 * 10),
        resources: None,
    }
}

/// Raft timings fast enough for elections to settle in well under a second.
pub fn fast_council_config() -> CouncilConfig {
    CouncilConfig {
        heartbeat_interval_ms: 50,
        election_timeout_min_ms: 200,
        election_timeout_max_ms: 400,
        snapshot_threshold: 1000,
        max_in_snapshot_log_to_keep: 500,
    }
}

/// Raft timings for a test that asserts no election happens. A heartbeat
/// starved for a few hundred milliseconds on a busy or instrumented host
/// ends a sub-second election timeout, and the election it starts is
/// legitimate; one to two seconds leaves room for that (#2801, #2955).
pub fn stable_council_config() -> CouncilConfig {
    CouncilConfig {
        election_timeout_min_ms: 1000,
        election_timeout_max_ms: 2000,
        ..fast_council_config()
    }
}

/// Sub-second hysteresis so the acceptance tests finish in seconds.
pub fn heal_reconciler_config() -> CouncilReconcilerConfig {
    CouncilReconcilerConfig {
        selection: CouncilSelectionConfig {
            min_node_age: Duration::from_secs(0),
            min_council_size: 3,
            max_council_size: 3,
            dead_window: Duration::from_millis(600),
            candidate_alive_window: Duration::from_millis(200),
            max_promotion_lag: 16,
            ..CouncilSelectionConfig::default()
        },
        tick_interval: Duration::from_millis(100),
        op_timeout: Duration::from_secs(1),
    }
}

/// Build a fresh five-node router with the first three initialised as voters.
pub async fn build_council() -> (Vec<Arc<CouncilNode>>, InMemoryRaftRouter) {
    let router = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    for index in 0..NAMES.len() {
        let network = InMemoryRaftNetworkFactory::new(rid(index), router.clone());
        let node = CouncilNode::new(
            rid(index),
            fast_council_config(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(rid(index), &node).await;
        nodes.push(Arc::new(node));
    }

    let mut members = BTreeMap::new();
    for index in 0..3 {
        members.insert(rid(index), node_info(index));
    }
    nodes[0].initialize(members).await.unwrap();
    (nodes, router)
}

/// Index of the leader among the three initial voters, as any of them sees
/// it, or `None` if none reports one within five seconds.
pub async fn initial_voter_leader_index(nodes: &[Arc<CouncilNode>]) -> Option<usize> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        for node in &nodes[..3] {
            if let Some(leader) = node.current_leader().await
                && let Some(pos) = (0..3).find(|i| rid(*i) == leader)
            {
                return Some(pos);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Fixture directories
// ---------------------------------------------------------------------------

#[path = "fixture_dir.rs"]
pub mod fixture_dir;
pub use fixture_dir::clear_fixture_dir;

// ---------------------------------------------------------------------------
// Fully wired node
// ---------------------------------------------------------------------------

/// Where a wired node's API learns its peers' API addresses.
#[derive(Debug, Clone, Copy)]
pub enum MembershipSource {
    /// Alive gossip members, API port = gossip port + 3.
    Gossip,
    /// The gossip directory's advertised API endpoints.
    Directory,
}

/// How to start one fully wired node.
/// What a node's agent shares with its task-array executor, as Bun wires it.
pub struct AgentExecution {
    /// The agent's execution budget: task attempts and app replicas share
    /// one ledger.
    pub budget: Arc<reliaburger::bun::execution_budget::ExecutionBudget>,
    /// The agent's list of running attempts, which faults target (#704).
    pub live_attempts: Arc<reliaburger::bun::live_attempts::LiveAttempts>,
    /// The process runtime under the agent's runtime, so an owned runner's
    /// attempts are instances the agent can signal.
    pub runtime: reliaburger::grill::process::ProcessGrill,
}

/// Builds a node's task-array service on what its agent shares.
pub type TaskArraysOnBudget = Box<
    dyn FnOnce(AgentExecution) -> Arc<reliaburger::bun::task_array_leader::TaskArrayService> + Send,
>;

pub struct WiredNodeOptions {
    pub name: String,
    /// First port of the node's block: gossip, +1 Raft, +2 reporting, +3 API.
    pub gossip_port: u16,
    pub seeds: Vec<SocketAddr>,
    /// Cancelling this token stops the node.
    pub shutdown: CancellationToken,
    /// A directory the test owns (a fresh temporary directory per test).
    /// The node keeps its data in `data_root/name`, so no other test or
    /// earlier run shares it, and it goes when the test removes the root.
    /// Nodes once defaulted to `$TMPDIR/<prefix>-<name>-<port>`, which
    /// nothing removed (#3039).
    pub data_root: PathBuf,
    pub stale_report_timeout_secs: u64,
    /// How long the leader holds a stale-but-alive node's placements.
    /// `None` uses the node default.
    pub stale_node_grace: Option<Duration>,
    /// `Some(interval)` gives the node a Mayo store with rollups at that
    /// interval, and runs the autoscaler alongside the scheduler.
    pub metrics_rollup: Option<Duration>,
    /// `Some` runs the leader scheduler with this learning period.
    pub scheduler: Option<ReconstructionSection>,
    /// Run the leader's lease reaper, as Bun does.
    pub lease_reaper: bool,
    pub membership: MembershipSource,
    /// Internal service identity for the placement reconciler and the API.
    pub service_identity: Option<String>,
    /// Seeds the API token store; `None` leaves the API without one.
    pub operator_token: Option<ApiToken>,
    /// Serve the development test policy that admits fault injection.
    pub fault_injection: bool,
    /// Node labels, for placement constraints.
    pub labels: BTreeMap<String, String>,
    /// Keep the node's data directory from an earlier run, so the node comes
    /// back the way `systemctl restart bun` brings it back: same Raft log,
    /// same volumes. `false` starts from an empty directory.
    pub keep_data_dir: bool,
    /// Task arrays: the executor and leader timings. `None` gives the API
    /// the default service with no executor.
    pub task_arrays: Option<Arc<reliaburger::bun::task_array_leader::TaskArrayService>>,
    /// Task arrays built on the agent's own execution budget. Takes
    /// precedence over `task_arrays`.
    pub task_arrays_on_agent_budget: Option<TaskArraysOnBudget>,
    /// Run plain `ProcessGrill`, as a node on `--runtime process` does: it
    /// refuses image apps and reports no container runtime (#914). `false`
    /// runs [`host_containers::HostContainers`], which runs them.
    pub process_only: bool,
    /// Most voters the council seats; `None` keeps Bun's default of seven.
    pub council_size_cap: Option<usize>,
    /// `Some` serves the node's API over TLS with this node certificate and
    /// makes every node-to-node API call with it, as Bun does on a cluster
    /// with node certificates (#3181): moved volumes then travel over mTLS
    /// to a target that proves who it is. `None` is the plaintext
    /// development cluster every other test runs. Gossip and Raft stay
    /// plaintext either way. A test that sets it also gives the nodes a
    /// service identity, and writes the CAs into the council's security
    /// state, which checks a peer's certificate against them.
    pub node_identity: Option<reliaburger::sesame::identity_store::NodeIdentity>,
    /// Release a leaving instance's backend through the leader, as `bun`
    /// does on a runc node with eBPF enforcement (#3275): the agent keeps
    /// durable discovery ownership under its data directory and asks the
    /// leader's `/v1/discovery/retire` whether every other node has dropped
    /// a backend before it frees the instance. That is the path rolling
    /// retirement (#1355), the remote WebSocket close (#2712) and a drain's
    /// retirement wait (#3221) take. `false` is a node on the process
    /// runtime, which retires an instance as soon as it has stopped and its
    /// own view has dropped it.
    ///
    /// The leader takes a release only over mTLS from a node certificate
    /// with the service token, so this needs `node_identity` and
    /// `service_identity`, and the CAs in the council's security state.
    /// A node with it also routes cluster services only while the leader
    /// keeps answering it (the view lease), as such a node in production
    /// does. It runs an owned process runtime, whose launch inventory
    /// the release reads, so it needs `process_only`: image apps are
    /// refused.
    pub producer_release: bool,
}

/// A running wired node and everything a test observes it through.
pub struct WiredNode {
    pub name: String,
    pub raft_id: u64,
    pub api_port: u16,
    pub council: Arc<CouncilNode>,
    pub metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    pub membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    pub aggregated_rx: watch::Receiver<AggregatedState>,
    pub directory_rx: watch::Receiver<NodeDirectory>,
    pub partition_blocklists: PartitionBlocklists,
    pub rollup_store: Arc<RwLock<RollupStore>>,
    /// This node's local metrics store, when `metrics_rollup` is set. The
    /// rollup worker ships its per-minute aggregates to the leader.
    pub mayo: Option<Arc<RwLock<reliaburger::mayo::store::MayoStore>>>,
    /// This node's agent command channel.
    pub cmd_tx: mpsc::Sender<AgentCommand>,
    /// The routing table the node's agent keeps, which a test can serve
    /// ingress from, as Bun's Wrapper does.
    pub routing_table: Arc<RwLock<reliaburger::wrapper::routing::RoutingTable>>,
    pub membership_table: Arc<RwLock<Vec<NodeMembershipInfo>>>,
    pub token_store: Option<TokenStore>,
    /// This node's event store, which its API streams from: a test records
    /// an event here to watch it arrive on another node's stream (#3220).
    pub event_store: Arc<RwLock<reliaburger::bun::events::EventStore>>,
    /// Whether this node's Raft metrics name itself as leader.
    pub thinks_leader: watch::Receiver<bool>,
    pub reconciler: JoinHandle<()>,
    /// Cancelling this token kills this node.
    pub shutdown: CancellationToken,
    /// Cancelling this token stops only the node's agent: gossip and Raft
    /// carry on, but its reports stop, as when a report worker wedges.
    pub agent_shutdown: CancellationToken,
    /// The node's readiness evidence, as its reporting worker sends it to
    /// the leader. A test degrades a subsystem here to drain the node, as
    /// `relish fault node-drain` does.
    pub readiness: reliaburger::bun::readiness::ReadinessTracker,
    /// The node's task-array service, whose leader view holds each node's
    /// live job-chunk count.
    pub task_arrays: Arc<reliaburger::bun::task_array_leader::TaskArrayService>,
    /// The roster the node's API keeps, live and down members, which says
    /// whether a node has gone.
    pub known_members: reliaburger::bun::api::KnownMembers,
    pub _runtime: runtime::ClusterRuntime,
    pub _tasks: TestTasks,
}

/// How long a dropped [`WiredNode`] waits for its council to stop, as Bun
/// does before it exits (`COUNCIL_STOP_TIMEOUT` in `src/bin/bun.rs`).
const COUNCIL_STOP_PATIENCE: Duration = Duration::from_secs(20);

/// A dropped node stops the way Bun does, and has stopped writing into its
/// data directory by the time the drop returns.
///
/// A test's data directory is a `TempDir` declared before its nodes, so it
/// is removed right after they drop. A task still running then writes into
/// the directory while it is being removed: the removal fails and leaves
/// files behind, which the gated suites' leak guard fails on (#3039). The
/// placement reconciler rewrites `applied-placements.json` and
/// `move-fence.json` mid-pass, and the council's stop writes the Raft log's
/// committed pointer after shutdown is cancelled (#3017), so the drop
/// cancels the node and waits for both. `_tasks` drops after this body
/// and waits for the agent and the node's other tasks (#3145).
///
/// Like [`TestTasks`], this needs Tokio's multi-thread runtime, which every
/// wired-node test uses.
impl Drop for WiredNode {
    fn drop(&mut self) {
        self.shutdown.cancel();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                // A test may have awaited the reconciler already, and a
                // finished `JoinHandle` mustn't be polled again.
                if !self.reconciler.is_finished()
                    && tokio::time::timeout(
                        reliaburger::bun::agent::shutdown_completion_bound()
                            + Duration::from_secs(5),
                        &mut self.reconciler,
                    )
                    .await
                    .is_err()
                {
                    self.reconciler.abort();
                }
                if !self._runtime.council_stop.wait(COUNCIL_STOP_PATIENCE).await {
                    eprintln!(
                        "wired node {}: the council did not stop within {COUNCIL_STOP_PATIENCE:?}",
                        self.name
                    );
                }
            })
        });
    }
}

/// Start one fully wired node: the same subsystems `bun --cluster` runs.
pub async fn start_wired_node(options: WiredNodeOptions) -> WiredNode {
    let name = options.name.clone();
    try_start_wired_node(options)
        .await
        .unwrap_or_else(|error| panic!("cannot start wired node {name}: {error}"))
}

/// The ports this test process stands in for apps on, each with its lease,
/// from [`listening_port`]. A `std` mutex: nothing holds it across an
/// `.await`, and the callers are synchronous.
static LISTENING: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());

/// How many leased ports [`listening_port`] tries before it gives up.
const LISTENING_ATTEMPTS: usize = 20;

/// Stand in for an app listening on a port of this test's own, and return
/// the port: lease one from the test range, bind `127.0.0.1` on it, and
/// accept every connection and close it at once, for the rest of the test
/// process. Put the port in the app's config.
///
/// An app with a `port` and no `[health]` is routed only once that port
/// accepts a connection (#634). The in-process cluster's nodes share one
/// host, so every replica's check probes the same `127.0.0.1:port`, and one
/// listener answers for all of them.
///
/// The port is leased, so no other test, in this run or in another one on
/// the host, binds it. Tests used to share fixed ports such as 8080, and the
/// test that bound one first took its stand-in with it when it ended (#3078).
/// A lease's free-port check can leave its port held by a child process on
/// macOS (#2597), so a port that won't bind is skipped for a fresh lease.
pub fn listening_port() -> u16 {
    for _ in 0..LISTENING_ATTEMPTS {
        let lease = reliaburger::testkit::ports::reserve_port_block_lease(1)
            .unwrap_or_else(|error| panic!("cannot lease a port to listen on: {error}"));
        let port = lease.base;
        let listener = match std::net::TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => listener,
            Err(error) if is_port_taken(&error) => continue,
            Err(error) => panic!("cannot listen on leased port {port}: {error}"),
        };
        LISTENING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(port);
        std::thread::spawn(move || {
            // The lease lives as long as the listener: the process's life.
            let _lease = lease;
            for stream in listener.incoming() {
                drop(stream);
            }
        });
        return port;
    }
    panic!("no leased port would bind after {LISTENING_ATTEMPTS} tries")
}

/// Check that this test stands in for an app on `port`, which
/// [`listening_port`] gave it. Panics otherwise: a fixed port in a test's
/// app config is one another test may hold (#3078).
pub fn assert_listening(port: u16) {
    let listening = LISTENING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&port);
    assert!(
        listening,
        "app port {port} isn't one this test got from listening_port(): \
         a fixed port may be another test's (#3078)"
    );
}

/// Ports a wired node binds from its gossip port up: gossip, Raft,
/// reporting and the API.
pub const PORTS_PER_WIRED_NODE: u16 = 4;

/// Ports in each wired node's share of [`TEST_WORKLOAD_PORTS`].
///
/// [`TEST_WORKLOAD_PORTS`]: reliaburger::testkit::ports::TEST_WORKLOAD_PORTS
const WIRED_NODE_WORKLOAD_PORTS: u16 = 300;

/// The workload port allocator for the wired node whose gossip port is
/// `gossip_port`: a 300-port share of the host ports a test Bun hands
/// workloads, [`TEST_WORKLOAD_PORTS`], outside the lease range. Nodes on
/// consecutive port blocks, as a test's nodes are, get shares of their own,
/// so two of a test's nodes never hand out the same port, as they never did
/// when each took its gossip port + 100 to + 400.
///
/// That old range lay inside the lease range, and the allocator probes each
/// candidate with a bind, so it could hold another test's leased port just
/// as that test's node bound it (#3079).
///
/// [`TEST_WORKLOAD_PORTS`]: reliaburger::testkit::ports::TEST_WORKLOAD_PORTS
pub fn wired_node_port_allocator(gossip_port: u16) -> PortAllocator {
    let range = reliaburger::testkit::ports::TEST_WORKLOAD_PORTS;
    let shares = (range.end - range.start) / WIRED_NODE_WORKLOAD_PORTS;
    let share = (gossip_port / PORTS_PER_WIRED_NODE) % shares;
    let start = range.start + share * WIRED_NODE_WORKLOAD_PORTS;
    PortAllocator::new(start, start + WIRED_NODE_WORKLOAD_PORTS)
}

/// Whether a node failed to start only because a port in its block was
/// taken. The node hasn't started, so a fixture whose node no one has been
/// told about yet may lease a fresh block and try again.
///
/// On macOS a port can be taken by our own process's children. There's no
/// `SOCK_CLOEXEC`, so a socket is inheritable from `socket()` until std
/// marks it close-on-exec, and a child another thread spawns in that gap
/// (a node's `buildah --version` probe, say) keeps it for its lifetime. A
/// lease's free-port check binds and closes every port in its block, so
/// such a child can hold a just-leased port when the node binds it (#2597).
pub fn is_port_taken(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::AddrInUse
}

/// [`start_wired_node`], returning the error when the cluster runtime fails
/// to start. Gossip binds first, so a taken gossip port fails before
/// anything runs; a later failure cancels what the runtime had started.
pub async fn try_start_wired_node(options: WiredNodeOptions) -> std::io::Result<WiredNode> {
    let WiredNodeOptions {
        name,
        gossip_port,
        seeds,
        shutdown,
        data_root,
        stale_report_timeout_secs,
        stale_node_grace,
        metrics_rollup,
        scheduler,
        lease_reaper,
        membership,
        service_identity,
        operator_token,
        fault_injection,
        labels,
        keep_data_dir,
        task_arrays,
        task_arrays_on_agent_budget,
        process_only,
        council_size_cap,
        node_identity,
        producer_release,
    } = options;
    if producer_release && (node_identity.is_none() || service_identity.is_none()) {
        return Err(std::io::Error::other(
            "producer_release needs node_identity and service_identity: the leader takes a release only over mTLS with the service token",
        ));
    }
    if producer_release && !process_only {
        return Err(std::io::Error::other(
            "producer_release runs the process runtime: set process_only",
        ));
    }
    // How this node reaches its peers' APIs: over mTLS with its node
    // certificate when it has one, plaintext otherwise.
    let cluster_http = match &node_identity {
        Some(identity) => reliaburger::cluster::ClusterHttp::secure(
            reliaburger::sesame::mtls::build_cluster_http_client(
                identity,
                reliaburger::sesame::mtls::CrlHandle::default(),
            )
            .map_err(std::io::Error::other)?,
        ),
        None => reliaburger::cluster::ClusterHttp::plaintext(),
    };
    let raft_port = gossip_port + 1;
    let reporting_port = gossip_port + 2;
    let api_port = gossip_port + 3;

    let data_dir = data_root.join(&name);
    if !keep_data_dir && let Err(error) = clear_fixture_dir(&data_dir) {
        // Starting on whatever is left would hand this node an earlier
        // run's state, and the test would fail somewhere unrelated (#721).
        panic!(
            "cannot clear wired-node data directory {}: {error}",
            data_dir.display()
        );
    }
    let reconciler_state_dir = data_dir.clone();

    let mayo = metrics_rollup.map(|_| {
        Arc::new(RwLock::new(reliaburger::mayo::store::MayoStore::new(
            data_dir.join("metrics"),
        )))
    });
    let readiness = reliaburger::bun::readiness::ReadinessTracker::new();
    readiness.register("agent", true).await;
    let node_readiness = readiness.clone();

    let (handle, cluster_runtime) = runtime::start(
        ClusterParams {
            node_name: name.clone(),
            gossip_addr: local(gossip_port),
            raft_port,
            reporting_port,
            api_port,
            reporting_config: ReportingTreeSection {
                report_interval_secs: REPORT_INTERVAL_SECS,
                max_events_per_report: 100,
                stale_report_timeout_secs,
                ..Default::default()
            },
            seeds,
            wrapping_ikm: None,
            bootstrap_security_state: None,
            bootstrap_council_size: None,
            data_dir,
            mayo: mayo.clone(),
            rollup_interval: metrics_rollup.unwrap_or(Duration::from_secs(60)),
            identity: None,
            backup: Default::default(),
            labels,
            self_disk_pressured_rx: None,
            job_capabilities_rx: None,
            ingress: true,
            readiness: Some(readiness.clone()),
            recovery_probe_window: None,
            council_size_cap,
        },
        shutdown.clone(),
    )
    .await?;

    let council = handle.council.clone().expect("cluster mode has a council");
    let membership_rx = handle.membership_rx.clone();
    let metrics_rx = handle
        .raft_metrics_rx
        .clone()
        .expect("cluster mode has raft metrics");
    let partition_blocklists = handle.partition_blocklists.clone();
    let aggregated_rx = cluster_runtime.aggregated_rx.clone();
    let rollup_store = Arc::clone(&cluster_runtime.rollup_store);
    let directory_rx = cluster_runtime.directory_rx.clone();

    // Real agent with a ProcessGrill that also runs image apps as host
    // processes, so tests can place volume apps (#914). It's built with the
    // cluster handle so it answers reporting snapshots with real capacity.
    // `ClusterHandle` isn't `Clone` (it owns `snapshot_rx`), so the agent
    // takes it and the node keeps clones of the watch receivers above.
    let (cmd_tx, cmd_rx) = mpsc::channel(256);
    // The agent stops with the node, or on its own to wedge its reports
    // while gossip carries on.
    let agent_shutdown = shutdown.child_token();
    let containers = if producer_release {
        // Durable discovery ownership reads the runtime's launch inventory,
        // which only an owned `ProcessGrill` keeps, as Bun's does.
        host_containers::HostContainers::process_only_with_owner(
            reconciler_state_dir.join("instances"),
        )
    } else if process_only {
        host_containers::HostContainers::process_only()
    } else {
        host_containers::HostContainers::new()
    };
    let process_runtime = containers.process_runtime();
    let mut agent = BunAgent::with_cluster(
        containers,
        wired_node_port_allocator(gossip_port),
        cmd_rx,
        agent_shutdown.clone(),
        handle,
        "default".to_string(),
    );
    agent.set_volumes_dir(reconciler_state_dir.join("volumes"));
    // The process runtime runs only host workloads (#914), so fixture apps
    // are `script` apps through `/bin/sh` or `exec` apps of these binaries.
    agent.set_process_config(
        reliaburger::config::process_workloads::ProcessWorkloadsConfig {
            allowed_binaries: [
                "/bin/sh",
                "/bin/sleep",
                "/bin/echo",
                "/bin/false",
                "/usr/bin/true",
            ]
            .into_iter()
            .map(Into::into)
            .collect(),
            mount_isolation: false,
        },
    );
    agent.set_node_capacity(8000, 16384);
    agent.set_readiness_tracker(readiness.clone());
    // Several agents share this host; don't spawn nft against the real
    // host firewall (`with_cluster` enables it by default on Linux).
    agent.set_perimeter_enabled(false);
    let task_arrays = match task_arrays_on_agent_budget {
        Some(build) => Some(build(AgentExecution {
            budget: agent.execution_budget(),
            live_attempts: agent.live_attempts(),
            runtime: process_runtime,
        })),
        None => task_arrays,
    };
    // Every API has a task-array service; a test that doesn't pass one gets
    // the API's own default, made here so the test can read it too (the OS
    // rollout reads its live job-chunk counts, #661).
    let custom_task_arrays = task_arrays.is_some();
    let task_arrays = task_arrays.unwrap_or_else(|| {
        Arc::new(reliaburger::bun::task_array_leader::TaskArrayService::new(
            None,
        ))
    });
    // The API answers status from the loop's published snapshot, and reads
    // the agent's event ring and deploy history, as Bun does.
    let status_reader = agent.status_reader();
    let mut events = reliaburger::bun::events::EventStore::new();
    // Each node keeps its own durable audit log under its data directory.
    events.set_audit_log(
        reliaburger::bun::audit::AuditLog::open(
            reconciler_state_dir.join(reliaburger::bun::audit::AUDIT_DIRECTORY),
            reliaburger::bun::audit::AuditLimits::from_total(1 << 20),
        )
        .expect("open the node's audit log"),
    );
    let event_store = Arc::new(RwLock::new(events));
    agent.set_event_store(Arc::clone(&event_store));
    let deploy_history = agent.deploy_history_handle();
    let routing_table = agent.routing_table_handle();
    if producer_release {
        // As `bun` wires a durable-discovery node: the instance records and
        // the discovery journal under the node's data directory, recovered
        // before the agent's first turn, and the client that asks the
        // leader to release a producer.
        agent.set_records_dir(reconciler_state_dir.join("instances"));
        let root_ca_der = node_identity
            .as_ref()
            .map(|identity| identity.root_ca_der.clone())
            .unwrap_or_default();
        agent
            .recover_consumer_ownership(
                &reconciler_state_dir.join("discovery"),
                reliaburger::bun::consumer_owners::ConsumerIdentity {
                    node_id: reliaburger::meat::NodeId::new(&name),
                    cluster_identity: {
                        use sha2::Digest;
                        sha2::Sha256::digest(&root_ca_der).into()
                    },
                },
            )
            .await
            .map_err(std::io::Error::other)?;
        agent.set_producer_release_client(
            reliaburger::cluster::producer::ProducerReleaseClient::new(
                cluster_http.clone().with_bearer(service_identity.clone()),
                metrics_rx.clone(),
                directory_rx.clone(),
                2, // api = raft + 2 in this port block
            ),
        );
    }
    let agent_task = reliaburger::bun::readiness::spawn_owned(
        "agent",
        true,
        readiness.clone(),
        agent_shutdown.clone(),
        move |ready| async move { agent.run_with_readiness(ready).await },
    );
    let mut tasks = vec![agent_task];

    // DELETE starts cleanup; the leader's reaper finishes it once workers
    // acknowledge retirement. Match Bun's lifecycle rather than leaving the
    // fixture permanently at HTTP 202 after the final acknowledgement.
    if lease_reaper {
        tasks.push(reliaburger::testkit::lease::spawn_cluster_lease_reaper(
            Arc::clone(&council),
            shutdown.clone(),
        ));
    }

    // Bun's leader-only agent lease reaper (#1686), with its audit records.
    tasks.push(reliaburger::bun::lease_reaper::spawn_lease_reaper(
        Arc::clone(&council),
        Some(Arc::clone(&event_store)),
        name.clone(),
        shutdown.clone(),
    ));
    // Bun's leader-only move loop (#657).
    tasks.push(tokio::spawn(reliaburger::bun::moves::run_move_leader(
        Arc::clone(&council),
        cluster_runtime.roster_rx.clone(),
        shutdown.clone(),
    )));
    // Bun's leader-only proposal reaper (#1682).
    tasks.push(reliaburger::bun::proposals::spawn_proposal_reaper(
        Arc::clone(&council),
        Some(Arc::clone(&event_store)),
        name.clone(),
        shutdown.clone(),
    ));

    let membership_table: Arc<RwLock<Vec<NodeMembershipInfo>>> = Arc::new(RwLock::new(Vec::new()));
    // Every member gossip has shown, so the relay and node-fault reversal
    // reach a node-killed peer as `bun` wires them.
    let known_members = KnownMembers::default();
    tasks.push(match membership {
        MembershipSource::Gossip => spawn_gossip_membership_table(
            cluster_runtime.roster_rx.clone(),
            Arc::clone(&membership_table),
            known_members.clone(),
            shutdown.clone(),
        ),
        MembershipSource::Directory => spawn_directory_membership_table(
            directory_rx.clone(),
            Arc::clone(&membership_table),
            shutdown.clone(),
        ),
    });

    // Leader scheduler with a fast learning period, so a fresh leader starts
    // scheduling within seconds of gaining coverage.
    let capacity_admission = scheduler.map(|reconstruction| {
        spawn_leader_scheduler(
            Arc::clone(&council),
            membership_rx.clone(),
            aggregated_rx.clone(),
            reliaburger::cluster::orchestrate::LeaderSchedulerSettings {
                dns_required: false,
                reconstruction,
                stale_node_grace: stale_node_grace.unwrap_or(Duration::from_secs(
                    ReportingTreeSection::default().stale_node_grace_secs,
                )),
                report_interval: Duration::from_secs(REPORT_INTERVAL_SECS),
                drain_view: {
                    // As `bun` fills it: the API's members and the node's
                    // task-array service. A test that passed none has only
                    // the API's default, which nothing syncs: no node runs
                    // job chunks, and the view is told so, or the default
                    // could never vouch for a count and no drain would end.
                    // The API's own drain route still reads that default, so
                    // in such a test `relish drain status` over the API never
                    // says drained while the timeline does. `bun` gives both
                    // the one synced service.
                    let view = reliaburger::cluster::orchestrate::DrainView::default();
                    view.set(
                        known_members.clone(),
                        custom_task_arrays.then(|| Arc::clone(&task_arrays)),
                    );
                    view
                },
                // A plaintext development cluster opts in (#657); one with
                // node certificates needs no opt-in.
                volume_transport: if node_identity.is_some() {
                    reliaburger::moves::VolumeTransport::NodeCertificates
                } else {
                    reliaburger::moves::VolumeTransport::InsecureOptIn
                },
            },
            None,
            Some(Arc::clone(&event_store)),
            shutdown.clone(),
        )
    });
    if capacity_admission.is_some() && metrics_rollup.is_some() {
        reliaburger::cluster::orchestrate::spawn_autoscaler(
            Arc::clone(&council),
            Arc::clone(&rollup_store),
            aggregated_rx.clone(),
            Duration::from_millis(500),
            Some(Arc::clone(&event_store)),
            shutdown.clone(),
        );
    }

    let transfer_policy = if node_identity.is_some() {
        reliaburger::moves::serving::VolumeTransferPolicy::default()
    } else {
        insecure_volume_transfer()
    };
    reliaburger::moves::serving::set_transfer_policy(&name, transfer_policy);
    // Placement reconciler: resolves the leader through Raft metrics OR the
    // gossip directory; on worker nodes only the latter exists.
    let reconciler = spawn_placement_reconciler(
        name.clone(),
        metrics_rx.clone(),
        directory_rx.clone(),
        2, // api = raft + 2 in this port block
        service_identity.clone(),
        cmd_tx.clone(),
        shutdown.clone(),
        cluster_http.clone(),
        Some(reconciler_state_dir),
        reliaburger::config::node::RuntimeSection::default().stop_confirmation_timeout(),
        None,
    );

    // HTTP API (serves /v1/placements for the reconcilers).
    let listener = tokio::net::TcpListener::bind(local(api_port))
        .await
        .unwrap();
    let token_store = operator_token.map(|token| Arc::new(RwLock::new(vec![token])));
    let app = if fault_injection {
        let static_capabilities = reliaburger::bun::capabilities::StaticCapabilities {
            cluster_mode: true,
            node_id: name.clone(),
            test_policy: reliaburger::testkit::safety::ClusterTestPolicy {
                safety_class: reliaburger::testkit::safety::ClusterSafetyClass::Development,
                allowed_operations: std::collections::BTreeSet::from([
                    reliaburger::testkit::safety::OperationPermission::AlterNodeState,
                    reliaburger::testkit::safety::OperationPermission::InjectWorkloadFaults,
                    reliaburger::testkit::safety::OperationPermission::InjectAgentWorkloadFaults,
                    reliaburger::testkit::safety::OperationPermission::ProvisionIsolatedWorkloads,
                    reliaburger::testkit::safety::OperationPermission::SaturateCapacity,
                ]),
                ..reliaburger::testkit::safety::ClusterTestPolicy::default()
            },
            ..reliaburger::bun::capabilities::StaticCapabilities::default()
        };
        api::router_with_upgrade(
            cmd_tx.clone(),
            None,
            None,
            Some(Arc::clone(&deploy_history)),
            None,
            None,
            Some(Arc::clone(&council)),
            token_store.clone(),
            service_identity,
            None,
            Some(Arc::clone(&membership_table)),
            None,
            None,
            api_port,
            Some(Arc::clone(&event_store)),
            None,
            // The leader reads rollout progress from these (#692).
            Some(aggregated_rx.clone()),
            "default".to_string(),
            Some(name.clone()),
            reliaburger::bun::build_runner::BuildSettings::with_timeout(900),
            cluster_http.clone(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            static_capabilities,
            readiness,
            None,
            None,
            Some(status_reader.clone()),
            Some(Arc::clone(&task_arrays)),
        )
    } else if custom_task_arrays {
        api::router_with_upgrade(
            cmd_tx.clone(),
            None,
            None,
            None,
            None,
            None,
            Some(Arc::clone(&council)),
            token_store.clone(),
            service_identity,
            None,
            Some(Arc::clone(&membership_table)),
            None,
            None,
            api_port,
            // The node's own ring, so a test can read the timeline back
            // through the API (#661).
            Some(Arc::clone(&event_store)),
            None,
            // The leader reads rollout progress from these (#692).
            Some(aggregated_rx.clone()),
            "default".to_string(),
            Some(name.clone()),
            reliaburger::bun::build_runner::BuildSettings::with_timeout(900),
            cluster_http.clone(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            reliaburger::bun::capabilities::StaticCapabilities::default(),
            readiness,
            None,
            None,
            None,
            Some(Arc::clone(&task_arrays)),
        )
    } else {
        api::router_with_upgrade(
            cmd_tx.clone(),
            None,
            None,
            Some(deploy_history),
            None,
            None,
            Some(Arc::clone(&council)),
            token_store.clone(),
            service_identity,
            None,
            Some(Arc::clone(&membership_table)),
            None,
            None,
            api_port,
            Some(Arc::clone(&event_store)),
            None,
            // The leader reads rollout progress from these (#692).
            Some(aggregated_rx.clone()),
            "default".to_string(),
            // A source serves its moved volumes under its own name (#657),
            // as Bun's API knows it.
            Some(name.clone()),
            reliaburger::bun::build_runner::BuildSettings::with_timeout(900),
            cluster_http.clone(),
            5050,
            "http",
            256 * 1024 * 1024,
            false,
            reliaburger::bun::capabilities::StaticCapabilities::default(),
            reliaburger::bun::readiness::ReadinessTracker::new(),
            None,
            None,
            Some(status_reader),
            Some(Arc::clone(&task_arrays)),
        )
    };
    let app = match capacity_admission {
        Some(admission) => app.layer(axum::Extension(admission)),
        None => app,
    };
    let known_members_handle = known_members.clone();
    let app = app.layer(axum::Extension(known_members));
    // A plaintext development cluster opts in to moving volumes without
    // node certificates, as `[security] allow_insecure_volume_transfer`
    // does (#657); one with them doesn't.
    let app = app.layer(axum::Extension(transfer_policy));
    // Gossip's own counters, read by `/v1/cluster/summary`, as `bun` wires them.
    let app = app.layer(axum::Extension(cluster_runtime.gossip_stats.clone()));
    // The council backup loop's state, read by `/v1/diagnostics` (#2016).
    let app = app.layer(axum::Extension(
        reliaburger::council::backup::BackupMonitor(cluster_runtime.backup_rx.clone()),
    ));
    // Like `bun`, every node finds the leader through the gossip directory,
    // which also names it to workers outside Raft.
    let app = app.layer(axum::Extension(api::LeaderDirectory(directory_rx.clone())));
    let api_shutdown = shutdown.clone();
    match &node_identity {
        // Over TLS as Bun serves it, so a handler sees the certificate the
        // caller presented in the handshake.
        Some(identity) => {
            let config = reliaburger::sesame::mtls::build_api_server_config(
                identity,
                reliaburger::sesame::mtls::CrlHandle::default(),
            )
            .map_err(std::io::Error::other)?;
            tasks.push(tokio::spawn(
                reliaburger::sesame::connection::serve_router_over_tls(
                    listener,
                    tokio_rustls::TlsAcceptor::from(config),
                    app,
                    reliaburger::sesame::connection::ConnectionTimeouts::PRODUCTION,
                    api_shutdown,
                ),
            ));
        }
        None => tasks.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { api_shutdown.cancelled().await })
                .await
                .ok();
        })),
    }

    // Derive a leadership watch from the Raft metrics.
    let (leader_tx, thinks_leader) = watch::channel(false);
    let mut leader_metrics_rx = metrics_rx.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            let is_leader = {
                let m = leader_metrics_rx.borrow();
                m.current_leader == Some(m.id)
            };
            let _ = leader_tx.send(is_leader);
            if leader_metrics_rx.changed().await.is_err() {
                break;
            }
        }
    }));

    Ok(WiredNode {
        raft_id: raft_id_from_name(&name),
        name,
        api_port,
        council,
        metrics_rx,
        membership_rx,
        aggregated_rx,
        directory_rx,
        partition_blocklists,
        rollup_store,
        mayo,
        cmd_tx,
        routing_table,
        membership_table,
        token_store,
        event_store,
        thinks_leader,
        reconciler,
        shutdown: shutdown.clone(),
        agent_shutdown,
        readiness: node_readiness,
        task_arrays,
        known_members: known_members_handle,
        _runtime: cluster_runtime,
        _tasks: TestTasks::new(shutdown, tasks),
    })
}

/// The development opt-in to moving volumes without node certificates.
fn insecure_volume_transfer() -> reliaburger::moves::serving::VolumeTransferPolicy {
    reliaburger::moves::serving::VolumeTransferPolicy {
        allow_insecure: true,
    }
}

/// The chunks of task array `batch_id` whose accepted report came from
/// `owner`, as `node` has applied them. A chunk whose accepted record was
/// folded past `MAX_ACCEPTED_RANGES` has no owner and isn't listed.
pub async fn chunks_accepted_from(
    node: &WiredNode,
    batch_id: u64,
    owner: &NodeId,
) -> std::collections::BTreeSet<u32> {
    let desired = node.council.desired_state().await;
    let Some(record) = desired.task_arrays.get(batch_id) else {
        return std::collections::BTreeSet::new();
    };
    (0..record.state.spec.chunk_count())
        .filter(|chunk| {
            record
                .state
                .accepted_grant(reliaburger::meat::task_array::ChunkId(*chunk))
                .is_some_and(|grant| grant.owner.as_ref() == Some(owner))
        })
        .collect()
}

/// Whether `node` has applied an entry of its own current term. A new
/// leader commits a blank entry at election, so once this holds, every
/// entry an earlier leader wrote while it led has been applied here too;
/// a later change can only come from this term.
pub fn applied_own_term(node: &WiredNode) -> bool {
    let metrics = node.metrics_rx.borrow();
    metrics
        .last_applied
        .is_some_and(|applied| applied.leader_id.get_term() == metrics.current_term)
}

/// Keep `table` in step with the alive gossip members (API = gossip + 3),
/// and `known` with gossip's whole roster.
fn spawn_gossip_membership_table(
    mut rx: watch::Receiver<Vec<MembershipSnapshot>>,
    table: Arc<RwLock<Vec<NodeMembershipInfo>>>,
    known: KnownMembers,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let roster: Vec<RosterMember> = rx
                .borrow()
                .iter()
                .map(|m| RosterMember {
                    info: NodeMembershipInfo {
                        node_id: m.node_id.clone(),
                        address: SocketAddr::new(m.address.ip(), m.address.port() + 3),
                        api_advertised: true,
                        jobs: None,
                        ingress: None,
                    },
                    gossip_address: m.address,
                    state: m.state,
                    incarnation: m.incarnation,
                    labels: m.labels.clone(),
                })
                .collect();
            *table.write().await = roster
                .iter()
                .filter(|m| m.state == NodeState::Alive)
                .map(|m| m.info.clone())
                .collect();
            known
                .refresh(roster, &Default::default(), std::time::Instant::now())
                .await;
            tokio::select! {
                _ = shutdown.cancelled() => break,
                changed = rx.changed() => if changed.is_err() { break },
            }
        }
    })
}

/// Keep `table` in step with the API endpoints the gossip directory carries.
fn spawn_directory_membership_table(
    mut rx: watch::Receiver<NodeDirectory>,
    table: Arc<RwLock<Vec<NodeMembershipInfo>>>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let snapshot = rx
                .borrow()
                .endpoints
                .iter()
                .map(|(node_id, endpoints)| NodeMembershipInfo {
                    node_id: node_id.clone(),
                    address: endpoints.api_address,
                    api_advertised: true,
                    jobs: None,
                    ingress: None,
                })
                .collect();
            *table.write().await = snapshot;
            tokio::select! {
                _ = shutdown.cancelled() => break,
                result = rx.changed() => if result.is_err() { break; },
            }
        }
    })
}
