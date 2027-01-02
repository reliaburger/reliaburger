//! Acceptance tests for council disaster recovery (Phase 12b.2, findings
//! D21/CP12): encrypted external backup/restore, full-council-loss recovery,
//! and disk-pressure leader deposition via `trigger().elect()`.
//!
//! The heavyweight in-process tests are gated behind `RELIABURGER_CLUSTER_TESTS=1`
//! because they run a real multi-node Raft cluster and wait out hysteresis
//! windows. The backup seal/restore unit tests live next to the module.
//!
//! Run the gated suite with:
//! `RELIABURGER_CLUSTER_TESTS=1 cargo test --test council_disaster_recovery`

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use reliaburger::cluster::runtime::{
    spawn_council_reconciler_with_config, spawn_council_reconciler_with_pressure,
    spawn_disk_pressure_consumer,
};
use reliaburger::council::divergence::Divergence;
use reliaburger::council::fence::FenceState;
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::InMemoryRaftNetworkFactory;
use reliaburger::council::types::RaftRequest;
use reliaburger::meat::NodeId;
use reliaburger::mustard::GossipConfig;
use reliaburger::mustard::directory::NodeDirectory;
use reliaburger::mustard::membership::MembershipSnapshot;
use reliaburger::mustard::protocol::MustardNode;
use reliaburger::mustard::transport::InMemoryNetwork;

#[path = "support/bun_process.rs"]
mod bun_process;
#[path = "support/cluster.rs"]
mod cluster_support;
use bun_process::{PortBlockReservation, reserve_port_block_lease};
use cluster_support::{
    NAMES, build_council, cluster_tests_enabled, fast_council_config, gossip_addr,
    heal_reconciler_config, initial_voter_leader_index, member, node_info, rid,
};

/// How often `wait_until` re-checks its condition in this binary.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

async fn wait_until(timeout: Duration, cond: impl FnMut() -> bool) -> bool {
    cluster_support::wait_until(timeout, POLL_INTERVAL, cond).await
}

// ---------------------------------------------------------------------------
// Step 0: verify trigger().elect() deposes the current leader.
// ---------------------------------------------------------------------------

/// The deposition mechanism this whole theme builds on: openraft 0.9 has no
/// graceful leadership transfer, so a follower's campaign at a higher term
/// deposes the leader. This shows only that the term advances and a single
/// leader settles; that leader may be the old one, because the election
/// after a deposition favours the longest log. Moving leadership needs the
/// old leader to hold its elections too, which
/// `leadership_moves_off_the_leader_every_time_under_write_load` shows (#755).
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn trigger_elect_advances_the_term_and_leadership_settles() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let (nodes, _router) = build_council().await;
    let leader = initial_voter_leader_index(&nodes)
        .await
        .expect("no leader elected");
    let leader_id = rid(leader);

    // A committed write so followers are caught up and electable.
    nodes[leader]
        .write(RaftRequest::ConfigSet {
            key: "k".to_string(),
            value: "v".to_string(),
        })
        .await
        .unwrap();

    let term_before = nodes[leader].metrics().borrow().current_term;

    // Pick a healthy follower and make it campaign. Its higher term deposes
    // the current leader; who wins the next election is not decided here.
    let follower = (0..3).find(|i| rid(*i) != leader_id).unwrap();
    nodes[follower].raft().trigger().elect().await.unwrap();

    let deposed = wait_until(Duration::from_secs(5), || {
        let term_now = nodes[follower].metrics().borrow().current_term;
        term_now > term_before
    })
    .await;
    assert!(deposed, "term did not advance after trigger().elect()");

    // Leadership settled on a single node again, and every voter agrees.
    let settled = wait_until(Duration::from_secs(5), || {
        let leaders: BTreeSet<Option<u64>> = (0..3)
            .map(|i| nodes[i].metrics().borrow().current_leader)
            .collect();
        leaders.len() == 1 && leaders.iter().next().unwrap().is_some()
    })
    .await;
    assert!(settled, "leadership did not settle after deposition");

    for node in &nodes {
        let _ = node.shutdown().await;
    }
}

// ---------------------------------------------------------------------------
// Step 4/5: leader deposition under disk pressure via the reconciler.
// ---------------------------------------------------------------------------

/// The transfer-seam verification wired through the real reconciler: the
/// leader is flagged under sustained disk pressure, the reconciler triggers an
/// election to hand off, and leadership moves to another voter. The pressured
/// node keeps its Raft up (this is resignation, not death), so the council
/// stays whole.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn pressured_leader_resigns_and_leadership_moves() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let (nodes, _router) = build_council().await;
    let leader = initial_voter_leader_index(&nodes)
        .await
        .expect("no leader elected");
    let leader_id = rid(leader);

    // A committed write so the followers are caught up and cleanly electable
    // (a bare-elected leader hasn't committed its own vote yet).
    nodes[leader]
        .write(RaftRequest::ConfigSet {
            key: "k".to_string(),
            value: "v".to_string(),
        })
        .await
        .unwrap();

    let now = Instant::now();
    let snapshot: Vec<MembershipSnapshot> = (0..3).map(|i| member(i, now)).collect();
    let (_membership_tx, membership_rx) = watch::channel(snapshot);

    // A shared pressured-voter set, as gossip would propagate it: every node
    // (in particular the follower that must depose) learns the leader is
    // resigning under disk pressure.
    let shutdown = CancellationToken::new();
    let (pressure_tx, pressure_rx) = watch::channel(BTreeSet::<u64>::new());
    #[allow(clippy::needless_range_loop)]
    for index in 0..3 {
        spawn_council_reconciler_with_pressure(
            Arc::clone(&nodes[index]),
            membership_rx.clone(),
            pressure_rx.clone(),
            1,
            rid(index),
            node_info(index),
            heal_reconciler_config(),
            shutdown.clone(),
        );
    }

    // Writes in flight while the follower campaigns, as in #646: the leader
    // often holds an entry the candidate lacks, so the candidate loses and
    // the old leader would win the next election if it could campaign.
    let writing = CancellationToken::new();
    let writer = spawn_writer(&nodes[..3], writing.clone());
    let term_before = nodes[leader].metrics().borrow().current_term;

    // Flag the leader as resigning under disk pressure.
    pressure_tx.send(BTreeSet::from([leader_id])).unwrap();

    // Leadership moves off the pressured node, and the pressured node never
    // wins it back in the meantime: a moved term alone isn't a handover.
    let moved = wait_until(Duration::from_secs(10), || {
        assert!(
            leading_term(&nodes, leader_id).is_none_or(|term| term <= term_before),
            "the pressured leader won leadership back"
        );
        nodes[leader]
            .metrics()
            .borrow()
            .current_leader
            .is_some_and(|l| l != leader_id)
    })
    .await;
    writing.cancel();
    let _ = writer.await;
    assert!(moved, "leadership did not move off the pressured leader");

    // A single leader settled, and it's a voter that isn't the pressured node.
    let settled = wait_until(Duration::from_secs(5), || {
        let leaders: BTreeSet<Option<u64>> = (0..3)
            .map(|i| nodes[i].metrics().borrow().current_leader)
            .collect();
        leaders.len() == 1
            && leaders
                .iter()
                .next()
                .unwrap()
                .is_some_and(|l| l != leader_id)
    })
    .await;
    assert!(settled, "leadership did not settle on a new voter");

    shutdown.cancel();
    for node in &nodes {
        let _ = node.shutdown().await;
    }
}

/// The highest term at which `id` was seen leading, sampled from `nodes`.
fn leading_term(nodes: &[Arc<reliaburger::council::CouncilNode>], id: u64) -> Option<u64> {
    nodes
        .iter()
        .map(|node| node.metrics().borrow().clone())
        .filter(|metrics| metrics.current_leader == Some(id))
        .map(|metrics| metrics.current_term)
        .max()
}

/// Keep writing to whichever voter leads until `stop`, so elections happen
/// while the leader holds entries its followers haven't received yet.
fn spawn_writer(
    nodes: &[Arc<reliaburger::council::CouncilNode>],
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let nodes: Vec<_> = nodes.to_vec();
    tokio::spawn(async move {
        let mut sequence = 0u64;
        while !stop.is_cancelled() {
            for node in &nodes {
                sequence += 1;
                let _ = tokio::time::timeout(
                    Duration::from_millis(200),
                    node.write(RaftRequest::ConfigSet {
                        key: "load".to_string(),
                        value: sequence.to_string(),
                    }),
                )
                .await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
}

/// The handover `POST /v1/cluster/elect` and disk-pressure deposition rely
/// on (#755): the leader holds its elections and another voter campaigns
/// until it leads. Five handovers in a row, under constant writes, must each
/// move leadership, and no old leader may win it back on the way.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn leadership_moves_off_the_leader_every_time_under_write_load() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let (nodes, _router) = build_council().await;
    let voters = &nodes[..3];
    let mut leader = initial_voter_leader_index(&nodes)
        .await
        .expect("no leader elected");
    let writing = CancellationToken::new();
    let writer = spawn_writer(voters, writing.clone());

    for round in 0..5 {
        let leader_id = rid(leader);
        let term_before = voters[leader].metrics().borrow().current_term;
        // The voter taking over is one of the others; which one wins is
        // Raft's choice by log length, and either is a handover.
        let candidate = (0..3).find(|index| *index != leader).unwrap();
        voters[leader].hold_elections_until(Instant::now() + Duration::from_secs(30));
        let new_leader = voters[candidate]
            .campaign_until_leadership_moves(
                Some(leader_id),
                Instant::now() + Duration::from_secs(20),
            )
            .await
            .unwrap_or_else(|error| panic!("round {round}: {error}"));
        assert_ne!(
            new_leader, leader_id,
            "round {round}: leadership did not move"
        );
        assert!(
            leading_term(voters, leader_id).is_none_or(|term| term <= term_before),
            "round {round}: the old leader won leadership back"
        );
        let released =
            wait_until(Duration::from_secs(5), || !voters[leader].elections_held()).await;
        assert!(
            released,
            "round {round}: the old leader's hold outlived the handover"
        );
        leader = (0..3).find(|index| rid(*index) == new_leader).unwrap();
    }

    writing.cancel();
    let _ = writer.await;
    for node in &nodes {
        let _ = node.shutdown().await;
    }
}

/// End-to-end through gossip (12b.2 T3 follow-up): unlike the test above, which
/// injects the pressured-voter set directly, this one drives the WHOLE
/// production signal path. A pressured follower advertises `disk_pressured` over
/// real gossip; the leader-side gossip node folds it into its directory; the
/// [`spawn_disk_pressure_consumer`] turns that directory plus the live voter set
/// into the Raft-id set; and the reconciler deposes the pressured node when it
/// leads. This is what closes the gap where production `start()` used to feed
/// the reconciler a permanently empty set.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn disk_pressure_advertised_over_gossip_drives_resignation() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let (nodes, _router) = build_council().await;
    let leader = initial_voter_leader_index(&nodes)
        .await
        .expect("no leader elected");
    let leader_id = rid(leader);

    // Commit a write so followers are caught up and cleanly electable.
    nodes[leader]
        .write(RaftRequest::ConfigSet {
            key: "k".to_string(),
            value: "v".to_string(),
        })
        .await
        .unwrap();

    // A two-node gossip fabric: the leader-side observer probes the pressured
    // voter and learns its `disk_pressured` bit purely from gossip. We drive
    // the pressured voter as whichever voter currently leads, so deposition is
    // observable.
    let net = InMemoryNetwork::new();
    let observer_gossip = gossip_addr(3); // a non-voter address, just a probe point
    let pressured_gossip = gossip_addr(leader);
    let observer_transport = net.register(observer_gossip).await;
    let pressured_transport = net.register(pressured_gossip).await;

    let mut observer = MustardNode::new(
        NodeId::new("observer"),
        observer_gossip,
        GossipConfig::default(),
        observer_transport,
    );
    let mut pressured = MustardNode::new(
        NodeId::new(NAMES[leader]),
        pressured_gossip,
        GossipConfig::default(),
        pressured_transport,
    );
    pressured.set_advertised_endpoints(9117, 9445, BTreeMap::new());
    let (pressure_advertise_tx, pressure_advertise_rx) = watch::channel(true);
    pressured.set_disk_pressured_watch(pressure_advertise_rx);
    let (directory_tx, directory_rx) = watch::channel(NodeDirectory::default());
    observer.set_directory_watch(directory_tx);
    observer.add_seed(NodeId::new(NAMES[leader]), pressured_gossip);

    let gossip_shutdown = CancellationToken::new();
    let pressured_shutdown = gossip_shutdown.clone();
    let pressured_handle = tokio::spawn(async move {
        pressured.run(pressured_shutdown).await;
    });
    // A few probe cycles so the observer learns the advertised pressure.
    for _ in 0..5 {
        observer.run_one_cycle().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let learned = wait_until(Duration::from_secs(5), || {
        directory_rx
            .borrow()
            .disk_pressured
            .contains(&NodeId::new(NAMES[leader]))
    })
    .await;
    assert!(
        learned,
        "observer never learned the pressured voter's bit over gossip"
    );

    // The consumer turns the gossip directory + live voters into the pressured
    // Raft-id set, exactly as production does, and feeds every reconciler.
    let shutdown = CancellationToken::new();
    let (pressure_tx, pressure_rx) = watch::channel(BTreeSet::<u64>::new());
    spawn_disk_pressure_consumer(
        Arc::clone(&nodes[leader]),
        directory_rx.clone(),
        pressure_tx,
        shutdown.clone(),
    );

    // The novel property this test pins: the pressured voter's Raft id reaches
    // the reconciler's input set purely from gossip. The reconciler acting on
    // that set (deposing the pressured leader, replacing a pressured follower)
    // is already covered by `pressured_leader_resigns_and_leadership_moves` and
    // the planner unit tests, which feed the set directly. Keeping this test to
    // the gossip half avoids a second heavy Raft-timing dependency.
    let pressured_ready = wait_until(Duration::from_secs(5), || {
        pressure_rx.borrow().contains(&leader_id)
    })
    .await;
    assert!(
        pressured_ready,
        "consumer never derived the pressured voter's Raft id from gossip"
    );

    // Clearing the advertised bit propagates the other way: the consumer drops
    // the voter from the set once gossip carries a healthy disk again.
    pressure_advertise_tx.send(false).unwrap();
    for _ in 0..5 {
        observer.run_one_cycle().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let cleared = wait_until(Duration::from_secs(5), || {
        !pressure_rx.borrow().contains(&leader_id)
    })
    .await;
    assert!(
        cleared,
        "consumer never dropped the voter after gossip cleared the bit"
    );

    shutdown.cancel();
    gossip_shutdown.cancel();
    drop(pressure_advertise_tx);
    let _ = pressured_handle.await;
    for node in &nodes {
        let _ = node.shutdown().await;
    }
}

// ---------------------------------------------------------------------------
// Step 5: full-council loss and recovery (black box).
// ---------------------------------------------------------------------------

/// The headline acceptance test. A three-voter council with two workers,
/// a backup taken, then every voter dies. A survivor restores from the
/// backup, re-bootstraps a fresh single-voter Raft with a new epoch, and the
/// self-healing reconciler regrows the council. The restored desired state
/// still knows the apps that were registered before the loss.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn full_council_loss_recovers_from_backup() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    use reliaburger::council::backup::{BackupConfig, seal_snapshot, unseal_snapshot};
    use reliaburger::council::recovery::recover_from_desired_state;

    let master_key = [7u8; 32];

    // 1. A three-voter council; register an app so there is state to lose.
    let (nodes, router) = build_council().await;
    let leader = initial_voter_leader_index(&nodes)
        .await
        .expect("no leader elected");
    nodes[leader]
        .write(RaftRequest::ConfigSet {
            key: "before-loss".to_string(),
            value: "present".to_string(),
        })
        .await
        .unwrap();

    // 2. Take a sealed backup of the leader's desired state.
    let desired = nodes[leader].desired_state().await;
    let payload = serde_json::to_vec(&desired).unwrap();
    let sealed = seal_snapshot(&master_key, &payload, &BackupConfig::default()).unwrap();

    // 3. Every voter dies.
    for node in nodes.iter().take(3) {
        let _ = node.shutdown().await;
    }

    // 4. A survivor (node-4) restores and re-bootstraps a single-voter Raft.
    let restored_bytes = unseal_snapshot(&master_key, &sealed).unwrap();
    let restored: reliaburger::council::types::DesiredState =
        serde_json::from_slice(&restored_bytes).unwrap();
    assert_eq!(
        restored.config.get("before-loss").map(String::as_str),
        Some("present"),
        "restored desired state lost its pre-loss config"
    );

    let network = InMemoryRaftNetworkFactory::new(rid(3), router.clone());
    let recovered = recover_from_desired_state(
        rid(3),
        node_info(3),
        fast_council_config(),
        network,
        MemLogStore::new(),
        restored,
    )
    .await
    .unwrap();
    router.register(rid(3), &recovered).await;
    let recovered = Arc::new(recovered);

    // The recovered node is the sole voter and leads.
    let became_leader = wait_until(Duration::from_secs(5), || {
        recovered
            .metrics()
            .borrow()
            .current_leader
            .is_some_and(|l| l == rid(3))
    })
    .await;
    assert!(became_leader, "recovered node did not become leader");

    // Its state carries the pre-loss config and a fresh recovery epoch.
    let state = recovered.desired_state().await;
    assert_eq!(
        state.config.get("before-loss").map(String::as_str),
        Some("present")
    );
    assert!(
        state.recovery_epoch > 0,
        "recovery did not stamp a new epoch"
    );

    // 5. The reconciler regrows the council from the surviving workers.
    let now = Instant::now();
    let snapshot: Vec<MembershipSnapshot> = [3usize, 4].iter().map(|i| member(*i, now)).collect();
    let (membership_tx, membership_rx) = watch::channel(snapshot);
    let shutdown = CancellationToken::new();

    // Bring node-5 up as a spare that can actually replicate.
    router.register(rid(4), &nodes[4]).await;

    spawn_council_reconciler_with_config(
        Arc::clone(&recovered),
        membership_rx.clone(),
        1,
        rid(3),
        node_info(3),
        heal_reconciler_config(),
        shutdown.clone(),
    );
    spawn_council_reconciler_with_config(
        Arc::clone(&nodes[4]),
        membership_rx,
        1,
        rid(4),
        node_info(4),
        heal_reconciler_config(),
        shutdown.clone(),
    );

    // Two live nodes keep one voter (D12, #694): node-5 never becomes a
    // second voter that quorum would then depend on. Regrowth onto three
    // nodes is `recovered_council_regrows_onto_a_fresh_node`.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        let voters: BTreeSet<u64> = recovered
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect();
        assert_eq!(
            voters,
            BTreeSet::from([rid(3)]),
            "two live nodes grew an even council"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    let _ = membership_tx;
    recovered
        .write(RaftRequest::ConfigSet {
            key: "after-recovery".to_string(),
            value: "present".to_string(),
        })
        .await
        .expect("the recovered single voter stopped committing");

    shutdown.cancel();
    let _ = recovered.shutdown().await;
    let _ = nodes[4].shutdown().await;
}

// ---------------------------------------------------------------------------
// Recovery-epoch fence: old voters returning after `council recover --force`.
// ---------------------------------------------------------------------------

/// Ports per fence node: gossip, +1 Raft, +2 reporting, +3 API.
const FENCE_PORTS_PER_NODE: u16 = 4;

/// Node slots across the fence tests: 0 to 2 for the split-brain test, 3
/// to 5 for the regrowth test, 6 to 8 for the two-survivor test, 9 to 11
/// for the slow-gossip test, and 12 to 14, 15 to 17, 18 to 20 and 21 to 24
/// for the four wiped-voter tests, and 25 to 33 for the three
/// diverged-member experiments, so their data directories stay apart
/// when `cargo test` runs them in one process.
const FENCE_SLOTS: u16 = 34;

/// A fence test's leased ports, one four-port block per node slot. The test
/// holds it until it ends, so no other fixture on the host binds a stopped
/// node's ports before the node comes back on them (#744).
struct FencePorts(PortBlockReservation);

impl FencePorts {
    fn lease() -> Self {
        Self(reserve_port_block_lease(FENCE_PORTS_PER_NODE * FENCE_SLOTS))
    }

    fn gossip(&self, index: usize) -> std::net::SocketAddr {
        std::net::SocketAddr::from((
            [127, 0, 0, 1],
            self.0.base + (index as u16) * FENCE_PORTS_PER_NODE,
        ))
    }
}

fn fence_data_dir(index: usize) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("rb-recovery-fence-{}-{index}", std::process::id()))
}

/// One running node of the split-brain test: the real cluster runtime, as
/// `bun --cluster` starts it, on a data directory that survives restarts.
struct FenceNode {
    data_dir: std::path::PathBuf,
    council: Arc<reliaburger::council::node::CouncilNode>,
    shutdown: CancellationToken,
    _handle: reliaburger::bun::agent::ClusterHandle,
    _runtime: reliaburger::cluster::runtime::ClusterRuntime,
}

impl FenceNode {
    /// Start node `index` on its persistent data directory. A restarted node
    /// may find its previous incarnation's redb files still locked for a
    /// moment while the old tasks wind down, so retry for a few seconds.
    async fn start(ports: &FencePorts, index: usize, seeds: Vec<std::net::SocketAddr>) -> Self {
        Self::start_as(ports, index, format!("fence{index}"), seeds).await
    }

    /// Start the machine in slot `index` (its address and its data
    /// directory) as the node `name`: a machine keeps its address when it
    /// is enrolled again under another name.
    async fn start_as(
        ports: &FencePorts,
        index: usize,
        name: String,
        seeds: Vec<std::net::SocketAddr>,
    ) -> Self {
        use reliaburger::cluster::runtime::{ClusterParams, start};
        let gossip = ports.gossip(index);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let shutdown = CancellationToken::new();
            let params = ClusterParams {
                node_name: name.clone(),
                gossip_addr: gossip,
                raft_port: gossip.port() + 1,
                reporting_port: gossip.port() + 2,
                api_port: gossip.port() + 3,
                reporting_config: Default::default(),
                seeds: seeds.clone(),
                wrapping_ikm: None,
                bootstrap_security_state: None,
                bootstrap_council_size: None,
                data_dir: fence_data_dir(index),
                mayo: None,
                rollup_interval: Duration::from_secs(60),
                identity: None,
                backup: Default::default(),
                labels: Default::default(),
                self_disk_pressured_rx: None,
                job_capabilities_rx: None,
                readiness: None,
                recovery_probe_window: None,
                council_size_cap: None,
            };
            match start(params, shutdown.clone()).await {
                Ok((mut handle, runtime)) => {
                    let council = handle.council.clone().expect("cluster mode has a council");
                    // Nothing answers the report worker's snapshot requests in
                    // this harness; drain them so its channel never fills.
                    let (_unused_tx, unused_rx) = tokio::sync::mpsc::channel(1);
                    let mut snapshot_rx = std::mem::replace(&mut handle.snapshot_rx, unused_rx);
                    tokio::spawn(async move { while snapshot_rx.recv().await.is_some() {} });
                    return Self {
                        data_dir: fence_data_dir(index),
                        council,
                        shutdown,
                        _handle: handle,
                        _runtime: runtime,
                    };
                }
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "node {index} did not start: {error}"
                    );
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }

    fn voters(&self) -> BTreeSet<u64> {
        self.council
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect()
    }

    /// Every member of the council as this node sees it, voters and
    /// learners.
    fn members(&self) -> BTreeSet<u64> {
        self.council
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .nodes()
            .map(|(id, _)| *id)
            .collect()
    }

    /// Stop the node and return once its Raft stores are free to open, as
    /// an offline `relish council recover` or the next start would open
    /// them. The node's sockets need no wait: `start` retries its binds.
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.council.shutdown().await;
        let data_dir = self.data_dir.clone();
        drop(self);
        wait_for_raft_stores_released(&data_dir).await;
    }
}

/// How long a stopped node's cancelled tasks may keep its redb files open.
/// Generous, because a loaded host can keep them running for seconds
/// (#2312); a healthy one releases them in milliseconds.
const STORE_RELEASE_DEADLINE: Duration = Duration::from_secs(60);

/// Wait until no task still holds the Raft log or snapshot store under
/// `data_dir`, by opening each one. A cancelled node's tasks wind down in
/// the background, and redb refuses a second open while one of them holds a
/// store, so a fixed sleep raced them on a loaded host (#2312).
async fn wait_for_raft_stores_released(data_dir: &std::path::Path) {
    let deadline = Instant::now() + STORE_RELEASE_DEADLINE;
    for name in ["log.redb", "snapshot.redb"] {
        let path = data_dir.join("raft").join(name);
        loop {
            let probe = path.clone();
            let held = tokio::task::spawn_blocking(move || {
                probe.exists()
                    && matches!(
                        redb::Database::open(&probe),
                        Err(redb::DatabaseError::DatabaseAlreadyOpen)
                    )
            })
            .await
            .unwrap();
            if !held {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{} was still open {STORE_RELEASE_DEADLINE:?} after its node stopped",
                path.display()
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

/// What a stopped node's Raft log holds from `from` on: each entry's whole
/// log id (term, leader, index) and what it writes, and how far the node had
/// committed. Experiment: shows which of two entries a node kept.
async fn stored_log(data_dir: &std::path::Path, from: u64) -> String {
    use openraft::storage::{RaftLogReader, RaftLogStorage};
    let mut store =
        reliaburger::council::durable_log::DurableLogStore::open(data_dir.join("raft/log.redb"))
            .unwrap();
    let committed = store.read_committed().await.unwrap();
    let mut lines = vec![format!("committed {committed:?}")];
    for entry in store.try_get_log_entries(from..).await.unwrap() {
        let mut payload = format!("{:?}", entry.payload);
        payload.truncate(90);
        lines.push(format!("    {} {payload}", entry.log_id));
    }
    lines.join("\n")
}

/// Write `key` through whichever of `nodes` will take it, within `timeout`.
/// Returns the index of the node that committed it, if any did.
async fn commit_on_any(nodes: &[&FenceNode], key: &str, timeout: Duration) -> Option<usize> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for (index, node) in nodes.iter().enumerate() {
            let write = node.council.write(RaftRequest::ConfigSet {
                key: key.to_string(),
                value: "written".to_string(),
            });
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(2), write).await {
                return Some(index);
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    None
}

/// The external report (split brain after `council recover --force`): two of
/// three voters stop, the operator recovers the survivor, and later the two
/// stopped voters come back. They still hold the old three-voter membership,
/// so between them they are a majority of it. The recovery-epoch fence must
/// keep them from forming or serving that quorum.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn old_voters_returning_after_recovery_cannot_form_a_quorum() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let ports = FencePorts::lease();
    for index in 0..3 {
        let _ = std::fs::remove_dir_all(fence_data_dir(index));
        // Bun stamps the state format before it starts the runtime.
        reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(index)).unwrap();
    }

    // 1. A three-voter council on real transports and durable storage.
    let n0 = FenceNode::start(&ports, 0, Vec::new()).await;
    let n1 = FenceNode::start(&ports, 1, vec![ports.gossip(0)]).await;
    let n2 = FenceNode::start(&ports, 2, vec![ports.gossip(0)]).await;
    let all_ids: BTreeSet<u64> = (0..3)
        .map(|i| reliaburger::cluster::identity::raft_id_from_name(&format!("fence{i}")))
        .collect();
    let formed = wait_until(Duration::from_secs(60), || {
        [&n0, &n1, &n2].iter().all(|n| n.voters() == all_ids)
    })
    .await;
    assert!(formed, "the council never grew to three voters");
    assert!(
        commit_on_any(&[&n0, &n1, &n2], "before-loss", Duration::from_secs(20))
            .await
            .is_some(),
        "the healthy council never committed a write"
    );
    let backup = n0.council.desired_state().await;

    // 2. Two voters stop: the majority is lost. The operator stops the
    //    survivor too and runs `council recover --force` against it offline.
    n1.stop().await;
    n2.stop().await;
    n0.stop().await;
    reliaburger::council::recovery::recover_data_dir(&fence_data_dir(0), backup, false).unwrap();

    // 3. The recovered survivor comes back alone on a new epoch and commits.
    let recovered = FenceNode::start(&ports, 0, Vec::new()).await;
    assert!(
        commit_on_any(&[&recovered], "after-recovery", Duration::from_secs(20))
            .await
            .is_some(),
        "the recovered council never committed a write"
    );
    assert_eq!(recovered.council.desired_state().await.recovery_epoch, 1);

    // 4. The two old voters return, with their pre-recovery data and seeds.
    let old1 = FenceNode::start(&ports, 1, vec![ports.gossip(0)]).await;
    let old2 = FenceNode::start(&ports, 2, vec![ports.gossip(0)]).await;

    // Between them they are two of the old membership's three voters, a
    // majority. They must never commit on it.
    let split = commit_on_any(&[&old1, &old2], "split-brain", Duration::from_secs(20)).await;
    assert_eq!(
        split, None,
        "an old-epoch voter committed a write after recovery: the old council formed a quorum"
    );

    // Both know they are fenced, and neither claims a leader any more.
    let fenced = wait_until(Duration::from_secs(20), || {
        [&old1, &old2].iter().all(|node| {
            node.council
                .recovery_fence()
                .is_some_and(|fence| fence.snapshot().fenced_by() == Some(1))
                && node.council.metrics().borrow().current_leader.is_none()
        })
    })
    .await;
    assert!(fenced, "the old voters never learned they were fenced");
    let refused = old1
        .council
        .write(RaftRequest::ConfigSet {
            key: "refused".to_string(),
            value: "never".to_string(),
        })
        .await;
    assert!(
        matches!(
            refused,
            Err(reliaburger::council::CouncilError::Fenced {
                epoch: 0,
                newer_epoch: 1
            })
        ),
        "a fenced voter must refuse writes with the fence error, got {refused:?}"
    );

    // Every node's own council status, compared the way `relish council
    // status`, the `relish status` header and `relish wtf` compare them,
    // shows the recovered council healthy and both old voters fenced.
    let mut observations = Vec::new();
    for (name, node) in [("fence0", &recovered), ("fence1", &old1), ("fence2", &old2)] {
        let metrics = node.council.metrics().borrow().clone();
        let status = reliaburger::bun::agent::council_status(&node.council, &metrics).await;
        observations.push(
            reliaburger::relish::council_view::CouncilNodeObservation::answered(name, &status),
        );
    }
    let summary = reliaburger::relish::council_view::summarise(&observations);
    assert_eq!(summary.epoch, Some(1));
    assert_eq!(summary.leaders, vec!["fence0".to_string()]);
    assert_eq!(summary.voters, vec!["fence0".to_string()]);
    assert!(summary.quorum_ok());
    let fenced: Vec<&str> = summary.fenced.iter().map(|n| n.node_id.as_str()).collect();
    assert_eq!(fenced, vec!["fence1", "fence2"]);
    assert_eq!(
        summary.epochs.len(),
        1,
        "fenced voters must not count as a council"
    );
    let table = reliaburger::relish::council_view::render_council_status(&observations, &summary);
    assert!(table.contains("fence1  fenced"), "council status:\n{table}");
    let header = reliaburger::relish::council_view::render_status_header(&summary);
    assert!(
        header.contains("warning: fenced: fence1"),
        "status header:\n{header}"
    );

    // The fence survives a restart: the old voter comes back still fenced.
    old2.stop().await;
    let old2 = FenceNode::start(&ports, 2, vec![ports.gossip(0)]).await;
    assert_eq!(
        old2.council
            .recovery_fence()
            .and_then(|fence| fence.snapshot().fenced_by()),
        Some(1),
        "a restarted old voter forgot its fence"
    );

    // The recovered council is unaffected and still commits.
    assert!(
        commit_on_any(&[&recovered], "still-serving", Duration::from_secs(10))
            .await
            .is_some(),
        "the recovered council stopped committing once the old voters returned"
    );

    old1.stop().await;
    old2.stop().await;
    recovered.stop().await;
    for index in 0..3 {
        let _ = std::fs::remove_dir_all(fence_data_dir(index));
    }
}

/// After recovery the council must be able to regrow onto nodes with a
/// fresh data directory: that is both how the reconciler replaces the lost
/// voters and how an operator re-enrols a wiped old voter. A fresh node
/// starts with no recovery epoch of its own, so it must accept the recovered
/// council's RPCs and adopt its epoch. Two fresh nodes join, because two
/// live nodes keep one voter (D12): the council grows from one voter to
/// three in a single change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn recovered_council_regrows_onto_a_fresh_node() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    // Node slots 3 to 5, so this test's data directories stay clear of
    // the test above's.
    let ports = FencePorts::lease();
    for index in 3..6 {
        let _ = std::fs::remove_dir_all(fence_data_dir(index));
        reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(index)).unwrap();
    }

    // A single-voter council, recovered offline from its own state.
    let first = FenceNode::start(&ports, 3, Vec::new()).await;
    assert!(
        commit_on_any(&[&first], "before-loss", Duration::from_secs(20))
            .await
            .is_some(),
        "the council never committed a write"
    );
    let backup = first.council.desired_state().await;
    first.stop().await;
    reliaburger::council::recovery::recover_data_dir(&fence_data_dir(3), backup, false).unwrap();
    // Its config still lists a join seed, as most nodes' do: recovery must
    // re-bootstrap it anyway.
    let recovered = FenceNode::start(&ports, 3, vec![ports.gossip(4)]).await;
    assert!(
        commit_on_any(&[&recovered], "after-recovery", Duration::from_secs(20))
            .await
            .is_some(),
        "the recovered council never committed a write"
    );

    // Two fresh nodes join and the reconciler grows the council onto both.
    let fresh = FenceNode::start(&ports, 4, vec![ports.gossip(3)]).await;
    let other = FenceNode::start(&ports, 5, vec![ports.gossip(3)]).await;
    let fresh_id = reliaburger::cluster::identity::raft_id_from_name("fence4");
    let grew = wait_until(Duration::from_secs(60), || {
        recovered.voters().len() == 3
            && recovered.voters().contains(&fresh_id)
            && fresh.voters().contains(&fresh_id)
    })
    .await;
    assert!(
        grew,
        "the recovered council never grew onto a fresh node (voters {:?})",
        recovered.voters()
    );

    // The joined node holds the recovered state, the restored keys included.
    let replicated = wait_until(Duration::from_secs(20), || {
        fresh
            .council
            .recovery_fence()
            .is_some_and(|fence| fence.snapshot().claimed_epoch() == Some(1) && !fence.is_fenced())
    })
    .await;
    assert!(
        replicated,
        "the fresh node never adopted the recovered epoch"
    );
    let state = fresh.council.desired_state().await;
    for key in ["before-loss", "after-recovery"] {
        assert!(
            state.config.contains_key(key),
            "the fresh voter is missing {key:?}: it never received the recovered state"
        );
    }

    fresh.stop().await;
    other.stop().await;
    recovered.stop().await;
    for index in 3..6 {
        let _ = std::fs::remove_dir_all(fence_data_dir(index));
    }
}

/// Form a three-voter council on fence slots `slots`, commit a write, and
/// stop every node, leaving three voters' data directories behind.
async fn form_and_stop_council(ports: &FencePorts, slots: [usize; 3]) {
    for index in slots {
        let _ = std::fs::remove_dir_all(fence_data_dir(index));
        reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(index)).unwrap();
    }
    let first = FenceNode::start(ports, slots[0], Vec::new()).await;
    let second = FenceNode::start(ports, slots[1], vec![ports.gossip(slots[0])]).await;
    let third = FenceNode::start(ports, slots[2], vec![ports.gossip(slots[0])]).await;
    let ids: BTreeSet<u64> = slots
        .iter()
        .map(|i| reliaburger::cluster::identity::raft_id_from_name(&format!("fence{i}")))
        .collect();
    let formed = wait_until(Duration::from_secs(60), || {
        [&first, &second, &third].iter().all(|n| n.voters() == ids)
    })
    .await;
    assert!(formed, "the council never grew to three voters");
    assert!(
        commit_on_any(
            &[&first, &second, &third],
            "before-loss",
            Duration::from_secs(20)
        )
        .await
        .is_some(),
        "the healthy council never committed a write"
    );
    // Let the write reach every voter's log before they stop.
    tokio::time::sleep(Duration::from_secs(1)).await;
    second.stop().await;
    third.stop().await;
    first.stop().await;
}

/// Recover `index` offline from its own data directory, the way `relish
/// council recover` does without `--from`.
async fn recover_from_own_stores(
    index: usize,
    force: bool,
) -> Result<reliaburger::council::types::RecoveryClaim, reliaburger::council::recovery::RecoveryError>
{
    use reliaburger::council::recovery::{RecoverySource, load_recovery_state, recover_data_dir};
    let source = RecoverySource::NodeDataDir(fence_data_dir(index));
    let state = load_recovery_state(&source, None).await?;
    recover_data_dir(&fence_data_dir(index), state, force)
}

/// #694: two survivors recovered independently, each from its own stores,
/// used to land on the same epoch and both accept writes. Now each draws
/// its own recovery id, so when they meet both fence themselves as a split.
/// The operator then recovers one side again: its stores say it is fenced,
/// so that takes `--force`, and it lands above the split epoch. That side
/// serves, and the other stays fenced: exactly one council.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn recovering_two_survivors_independently_fences_one() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    // Fence slots 6 to 8, clear of the tests above.
    let ports = FencePorts::lease();
    form_and_stop_council(&ports, [6, 7, 8]).await;

    // 1. Two operators each recover a different survivor from its own
    //    stores. Same epoch, different recovery ids.
    let a_claim = recover_from_own_stores(6, false).await.unwrap();
    let b_claim = recover_from_own_stores(7, false).await.unwrap();
    assert_eq!(a_claim.epoch, b_claim.epoch);
    assert_ne!(
        a_claim.id, b_claim.id,
        "two recoveries shared a recovery id"
    );

    // 2. Both come up and see each other over gossip: a split. Both fence.
    let a = FenceNode::start(&ports, 6, vec![ports.gossip(7)]).await;
    let b = FenceNode::start(&ports, 7, vec![ports.gossip(6)]).await;
    let split = wait_until(Duration::from_secs(30), || {
        [&a, &b].iter().all(|node| {
            node.council
                .recovery_fence()
                .is_some_and(|fence| fence.snapshot().split_with().is_some())
        })
    })
    .await;
    assert!(split, "two councils on one epoch never noticed each other");
    assert_eq!(
        commit_on_any(&[&a, &b], "after-split", Duration::from_secs(5)).await,
        None,
        "a split-fenced council committed a write"
    );
    let mut observations = Vec::new();
    for (name, node) in [("fence6", &a), ("fence7", &b)] {
        let metrics = node.council.metrics().borrow().clone();
        let status = reliaburger::bun::agent::council_status(&node.council, &metrics).await;
        observations.push(
            reliaburger::relish::council_view::CouncilNodeObservation::answered(name, &status),
        );
    }
    let summary = reliaburger::relish::council_view::summarise(&observations);
    assert!(
        summary.warnings()[0].starts_with("split: two recoveries share an epoch"),
        "warnings: {:?}",
        summary.warnings()
    );

    // 3. The operator keeps side A: its stores say it is fenced, so plain
    //    recovery refuses, and --force lands it above the split epoch.
    a.stop().await;
    b.stop().await;
    let refused = recover_from_own_stores(6, false).await;
    assert!(
        matches!(
            refused,
            Err(reliaburger::council::recovery::RecoveryError::FencedSource { .. })
        ),
        "recovering a fenced data directory must need --force, got {refused:?}"
    );
    let kept = recover_from_own_stores(6, true).await.unwrap();
    assert_eq!(kept.epoch, a_claim.epoch + 1);

    let a = FenceNode::start(&ports, 6, vec![ports.gossip(7)]).await;
    let b = FenceNode::start(&ports, 7, vec![ports.gossip(6)]).await;
    assert!(
        commit_on_any(&[&a], "after-resolution", Duration::from_secs(20))
            .await
            .is_some(),
        "the kept council never committed"
    );
    let one_council = wait_until(Duration::from_secs(20), || {
        b.council
            .recovery_fence()
            .is_some_and(|fence| fence.snapshot().fenced_by() == Some(kept.epoch))
    })
    .await;
    assert!(
        one_council,
        "the other side never learned of the newer epoch"
    );
    assert_eq!(
        commit_on_any(&[&b], "other-side", Duration::from_secs(5)).await,
        None,
        "the fenced side committed a write"
    );

    a.stop().await;
    b.stop().await;
    for index in 6..9 {
        let _ = std::fs::remove_dir_all(fence_data_dir(index));
    }
}

/// #2312: `FenceNode::stop` returns only once a task that still holds a
/// stopped node's Raft store has let it go, however long that takes, so
/// the offline open that follows never finds it locked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn stop_waits_for_a_lingering_task_to_release_the_raft_store() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("raft")).unwrap();
    let log = dir.path().join("raft").join("log.redb");
    let held = redb::Database::create(&log).unwrap();
    // Longer than the fixed 500 ms the harness used to sleep.
    let hold_for = Duration::from_secs(2);
    let started = Instant::now();
    let lingering = tokio::spawn(async move {
        tokio::time::sleep(hold_for).await;
        drop(held);
    });

    wait_for_raft_stores_released(dir.path()).await;

    assert!(
        started.elapsed() >= hold_for,
        "returned after {:?}, while a task still held the store",
        started.elapsed()
    );
    lingering.await.unwrap();
    redb::Database::open(&log).expect("the released store opens");
}

/// #694: a restarted old voter used to serve Raft five seconds after its
/// process started, whatever gossip had shown it. Two old voters that came
/// back while the recovered node was still out of reach would then elect a
/// leader on the old epoch and acknowledge writes, and lose them once they
/// heard of the recovery. Now the probe window opens only once gossip has
/// synced and lasts two anti-entropy intervals, unless every persisted peer
/// has advertised sooner: the recovered node, back eight seconds later, is
/// heard before the old voters ever serve.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn slow_gossip_restart_never_acknowledges_on_the_old_epoch() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    // Fence slots 9 to 11, clear of the tests above.
    let ports = FencePorts::lease();
    form_and_stop_council(&ports, [9, 10, 11]).await;
    let backup = reliaburger::council::recovery::load_recovery_state(
        &reliaburger::council::recovery::RecoverySource::NodeDataDir(fence_data_dir(9)),
        None,
    )
    .await
    .unwrap();
    reliaburger::council::recovery::recover_data_dir(&fence_data_dir(9), backup, false).unwrap();

    // The two old voters come back first, with the recovered node still
    // down: they can only hear each other.
    let old1 = FenceNode::start(&ports, 10, Vec::new()).await;
    let old2 = FenceNode::start(&ports, 11, Vec::new()).await;

    // Write against them for longer than the old fixed window, while the
    // recovered node returns eight seconds in. Its join list names an old
    // voter, as a real node's would, so gossip reaches them once it is up.
    let late_start = async {
        tokio::time::sleep(Duration::from_secs(8)).await;
        FenceNode::start(&ports, 9, vec![ports.gossip(10)]).await
    };
    let old = [&old1, &old2];
    let (acknowledged, recovered) = tokio::join!(
        commit_on_any(&old, "old-epoch", Duration::from_secs(20)),
        late_start
    );
    assert_eq!(
        acknowledged, None,
        "an old voter acknowledged a write on the replaced epoch"
    );

    let fenced = wait_until(Duration::from_secs(30), || {
        [&old1, &old2].iter().all(|node| {
            node.council
                .recovery_fence()
                .is_some_and(|fence| fence.snapshot().fenced_by() == Some(1))
        })
    })
    .await;
    assert!(fenced, "the old voters never learned of the recovery");
    assert!(
        commit_on_any(&[&recovered], "recovered", Duration::from_secs(20))
            .await
            .is_some(),
        "the recovered council never committed"
    );

    old1.stop().await;
    old2.stop().await;
    recovered.stop().await;
    for index in 9..12 {
        let _ = std::fs::remove_dir_all(fence_data_dir(index));
    }
}

// ---------------------------------------------------------------------------
// Probe: a voter that comes back under its name with an empty data directory.
// ---------------------------------------------------------------------------

/// PROBE, written to fail while the bug it describes is real. It is left out
/// of `make test-cluster` by name, and `make test-wiped-voter-probes` runs it
/// with the two probes below. Its two-minute watch of the returning leader
/// is longer than nextest allows one test, so to see all of it:
///
/// ```text
/// RELIABURGER_CLUSTER_TESTS=1 cargo test --test council_disaster_recovery -- --ignored \
///     --exact a_voter_that_returns_with_an_empty_data_directory_cannot_lose_an_accepted_change --nocapture
/// ```
///
/// Three voters: L (the leader), W and D. D stops. A change is then
/// accepted by L and W, which is a majority, so the council has promised
/// it. W stops and loses its data directory, as a machine does when its
/// disk is replaced or it is reinstalled, and L stops while W is away. D
/// comes back with its old data, which lacks the change, and then W comes
/// back under its old name with nothing: no log, no saved vote.
///
/// A node's Raft id is a hash of its name, so W is the same voter to D as
/// before. What should hold is one of two things: D and W elect no leader
/// (neither can show it holds everything the council accepted), or the
/// leader they elect still has the change. What must not happen is a
/// leader without it, because then an accepted change is gone.
///
/// What this drives for real: `cluster::runtime::start`, as `bun --cluster`
/// runs it, with gossip over UDP, Raft over HTTP with its admission checks,
/// the recovery fence and the durable log. What it replaces: the enrolment.
/// A reinstalled machine joins with a join token and gets a new
/// certificate; these nodes run without node identities, as every test on
/// this fixture does, so there is no token and no certificate. W "joins
/// again" by starting on an empty data directory with a seed, which is
/// what a node does once it is enrolled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "probe that fails on purpose until a wiped voter is handled; run with make test-wiped-voter-probes"]
async fn a_voter_that_returns_with_an_empty_data_directory_cannot_lose_an_accepted_change() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    const SLOTS: [usize; 3] = [12, 13, 14];
    let name = |slot: usize| format!("fence{slot}");
    let id = |slot: usize| reliaburger::cluster::identity::raft_id_from_name(&name(slot));
    let accepted_by =
        |state: &reliaburger::council::types::DesiredState| state.config.get("accepted").cloned();
    let ports = FencePorts::lease();
    for slot in SLOTS {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
        reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(slot)).unwrap();
    }

    // 1. A three-voter council on real transports and durable storage.
    let mut nodes = vec![
        FenceNode::start(&ports, SLOTS[0], Vec::new()).await,
        FenceNode::start(&ports, SLOTS[1], vec![ports.gossip(SLOTS[0])]).await,
        FenceNode::start(&ports, SLOTS[2], vec![ports.gossip(SLOTS[0])]).await,
    ];
    let all_ids: BTreeSet<u64> = SLOTS.iter().map(|slot| id(*slot)).collect();
    let formed = wait_until(Duration::from_secs(60), || {
        nodes.iter().all(|n| n.voters() == all_ids)
    })
    .await;
    assert!(formed, "the council never grew to three voters");
    let refs: Vec<&FenceNode> = nodes.iter().collect();
    assert!(
        commit_on_any(&refs, "before", Duration::from_secs(20))
            .await
            .is_some(),
        "the healthy council never committed a write"
    );
    let leader_id = nodes[0]
        .council
        .metrics()
        .borrow()
        .current_leader
        .expect("a council that commits has a leader");
    let leader_at = SLOTS
        .iter()
        .position(|slot| id(*slot) == leader_id)
        .expect("the leader is one of the three");
    // L is the leader; W and D are the other two, in slot order.
    let l_slot = SLOTS[leader_at];
    let l = nodes.remove(leader_at);
    let d = nodes.pop().unwrap();
    let w = nodes.pop().unwrap();
    let slot_of = |node: &FenceNode| {
        SLOTS
            .iter()
            .copied()
            .find(|slot| fence_data_dir(*slot) == node.data_dir)
            .unwrap()
    };
    let (w_slot, d_slot) = (slot_of(&w), slot_of(&d));
    eprintln!(
        "probe: L = {}, W = {}, D = {}",
        name(l_slot),
        name(w_slot),
        name(d_slot)
    );

    // 2. D stops. It keeps its seat: nothing can take it in a cluster of
    //    three.
    d.stop().await;

    // 3. L and W accept a change. Two of three voters is a majority, so
    //    the write succeeds, and W has applied it.
    let write = l.council.write(RaftRequest::ConfigSet {
        key: "accepted".to_string(),
        value: "by L and W".to_string(),
    });
    let written = tokio::time::timeout(Duration::from_secs(20), write).await;
    assert!(
        matches!(written, Ok(Ok(_))),
        "L and W never accepted the change: {written:?}"
    );
    let mut on_w = None;
    for _ in 0..200 {
        on_w = accepted_by(&w.council.desired_state().await);
        if on_w.is_some() {
            break;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    assert_eq!(
        on_w.as_deref(),
        Some("by L and W"),
        "W never applied the change"
    );
    assert_eq!(
        accepted_by(&l.council.desired_state().await).as_deref(),
        Some("by L and W")
    );

    // 4. W stops and loses its whole data directory. L stops while W is
    //    away. Its data stays on its disk, untouched.
    w.stop().await;
    std::fs::remove_dir_all(fence_data_dir(w_slot)).unwrap();
    reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(w_slot)).unwrap();
    // Experiment: the entries around the change, before and after L returns.
    let around = l
        .council
        .metrics()
        .borrow()
        .last_applied
        .map_or(0, |id| id.index.saturating_sub(2));
    l.stop().await;
    eprintln!(
        "probe: L's log before it returns: {}",
        stored_log(&fence_data_dir(l_slot), around).await
    );

    // 5. D comes back with its old data. Alone it is one voter of three,
    //    and it has never seen the change.
    let d = FenceNode::start(&ports, d_slot, vec![ports.gossip(l_slot)]).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        accepted_by(&d.council.desired_state().await),
        None,
        "D has the change, so this run can't show what the probe is for"
    );
    assert_ne!(
        d.council.metrics().borrow().current_leader,
        Some(id(d_slot)),
        "D leads alone"
    );

    // 6. W comes back under its old name, empty, seeded with D.
    let w = FenceNode::start(&ports, w_slot, vec![ports.gossip(d_slot)]).await;

    // Do D and W elect a leader, and does it take a write?
    let pair = [id(d_slot), id(w_slot)];
    let leads = |node: &FenceNode, own: u64| {
        let metrics = node.council.metrics().borrow().clone();
        metrics.current_leader == Some(own) && metrics.state.is_leader()
    };
    let elected = wait_until(Duration::from_secs(45), || {
        leads(&d, pair[0]) || leads(&w, pair[1])
    })
    .await;
    let after = if elected {
        commit_on_any(&[&d, &w], "after", Duration::from_secs(20)).await
    } else {
        None
    };
    let d_state = d.council.desired_state().await;
    let w_state = w.council.desired_state().await;
    let leader_name = if leads(&d, pair[0]) {
        Some(name(d_slot))
    } else if leads(&w, pair[1]) {
        Some(name(w_slot))
    } else {
        None
    };
    let leader_has = match &leader_name {
        Some(leader) if *leader == name(d_slot) => accepted_by(&d_state),
        Some(_) => accepted_by(&w_state),
        None => None,
    };
    eprintln!(
        "probe: D and W elected a leader: {elected} ({leader_name:?}); a write after that \
         committed: {}; the accepted change on the leader: {leader_has:?}; on D: {:?}; on W: \
         {:?}; D's term {}, W's term {}; W's voters {:?}",
        after.is_some(),
        accepted_by(&d_state),
        accepted_by(&w_state),
        d.council.metrics().borrow().current_term,
        w.council.metrics().borrow().current_term,
        w.voters(),
    );

    // 7. L comes back with the change still in its log. What does the
    //    cluster make of it: does L give the change up, do the nodes stay
    //    split, or does something stop? Reported every ten seconds for two
    //    minutes, not asserted: step 6 is the claim.
    let returning = Instant::now();
    let l = FenceNode::start(&ports, l_slot, vec![ports.gossip(d_slot)]).await;
    let serving = wait_until(Duration::from_secs(30), || {
        fence_state(&l) != Some(FenceState::Probing)
    })
    .await;
    eprintln!(
        "probe: L serves Raft: {serving}, {:?} after its start began",
        returning.elapsed()
    );
    let noticed = wait_until(Duration::from_secs(5), || diverged(&l).is_some()).await;
    eprintln!(
        "probe: L noticed: {noticed}, {:?} after its start began: {:?}",
        returning.elapsed(),
        fence_state(&l)
    );
    let describe = |label: &str, node: &FenceNode, accepted: Option<String>| {
        let metrics = node.council.metrics().borrow().clone();
        format!(
            "{label}: state {:?}, leader {:?}, term {}, last log {:?}, applied {:?}, raft \
             running {}, fence {:?}, accepted change {accepted:?}",
            metrics.state,
            metrics.current_leader,
            metrics.current_term,
            metrics.last_log_index,
            metrics.last_applied.map(|id| id.index),
            match &metrics.running_state {
                Ok(()) => "yes".to_string(),
                Err(fatal) => format!("NO ({fatal})"),
            },
            fence_state(node),
        )
    };
    eprintln!(
        "probe: ids L = {}, W = {}, D = {}",
        id(l_slot),
        id(w_slot),
        id(d_slot)
    );
    for seconds in [10, 20, 30, 60, 90, 120] {
        let waited = if seconds <= 30 { 10 } else { 30 };
        tokio::time::sleep(Duration::from_secs(waited)).await;
        eprintln!(
            "probe: {seconds} s after L came back:\n  {}\n  {}\n  {}",
            describe("L", &l, accepted_by(&l.council.desired_state().await)),
            describe("W", &w, accepted_by(&w.council.desired_state().await)),
            describe("D", &d, accepted_by(&d.council.desired_state().await)),
        );
    }
    let healed_write = commit_on_any(&[&d, &w, &l], "after-l", Duration::from_secs(20)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut has_late_write = Vec::new();
    for (label, node) in [("L", &l), ("W", &w), ("D", &d)] {
        let state = node.council.desired_state().await;
        has_late_write.push(format!(
            "{label} has the write made after L returned: {}",
            state.config.contains_key("after-l")
        ));
    }
    eprintln!(
        "probe: a write two minutes after L came back committed: {} (through node index \
         {healed_write:?} of [D, W, L]); {}",
        healed_write.is_some(),
        has_late_write.join("; ")
    );

    d.stop().await;
    w.stop().await;
    l.stop().await;
    for (label, slot) in [("L", l_slot), ("W", w_slot), ("D", d_slot)] {
        eprintln!(
            "probe: {label}'s log at the end: {}",
            stored_log(&fence_data_dir(slot), around).await
        );
    }
    for slot in SLOTS {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
    }

    // Either the cluster refused to make progress, or the change survived.
    assert!(
        !elected || leader_has.as_deref() == Some("by L and W"),
        "a change that L and W had accepted is gone: after W came back with an empty data \
         directory, {leader_name:?} was elected by D and W without it (a later write \
         committed: {})",
        after.is_some()
    );
}

fn fence_state(node: &FenceNode) -> Option<FenceState> {
    node.council
        .recovery_fence()
        .map(|fence| fence.snapshot().state)
}

fn diverged(node: &FenceNode) -> Option<Divergence> {
    match fence_state(node) {
        Some(FenceState::Diverged(divergence)) => Some(divergence),
        _ => None,
    }
}

/// A council after the fault of the probe above: L and W accepted a change,
/// W lost its data directory, and D and W elected a leader without the
/// change and committed a write. L is stopped, its data intact.
struct LostChange {
    l_slot: usize,
    w_slot: usize,
    d_slot: usize,
    w: FenceNode,
    d: FenceNode,
}

fn forget_data_dir(slot: usize) {
    let _ = std::fs::remove_dir_all(fence_data_dir(slot));
    reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(slot)).unwrap();
}

async fn council_that_lost_a_change(ports: &FencePorts, slots: [usize; 3]) -> LostChange {
    let id =
        |slot: usize| reliaburger::cluster::identity::raft_id_from_name(&format!("fence{slot}"));
    slots.into_iter().for_each(forget_data_dir);
    let mut nodes = BTreeMap::new();
    for slot in slots {
        let seeds = if slot == slots[0] {
            Vec::new()
        } else {
            vec![ports.gossip(slots[0])]
        };
        nodes.insert(slot, FenceNode::start(ports, slot, seeds).await);
    }
    let everyone: BTreeSet<u64> = slots.into_iter().map(id).collect();
    assert!(
        wait_until(Duration::from_secs(60), || nodes
            .values()
            .all(|node| node.voters() == everyone))
        .await,
        "the council never grew to three voters"
    );
    let all: Vec<&FenceNode> = nodes.values().collect();
    commit_on_any(&all, "before", Duration::from_secs(20))
        .await
        .expect("the healthy council never committed");
    let leader = nodes[&slots[0]].council.metrics().borrow().current_leader;
    let l_slot = slots
        .into_iter()
        .find(|slot| Some(id(*slot)) == leader)
        .expect("one of the three leads");
    let l = nodes.remove(&l_slot).unwrap();
    let (d_slot, d) = nodes.pop_last().unwrap();
    let (w_slot, w) = nodes.pop_last().unwrap();

    d.stop().await;
    commit_on_any(&[&l], "accepted", Duration::from_secs(20))
        .await
        .expect("L and W never accepted the change");
    w.stop().await;
    l.stop().await;
    forget_data_dir(w_slot);
    let d = FenceNode::start(ports, d_slot, vec![ports.gossip(l_slot)]).await;
    let w = FenceNode::start(ports, w_slot, vec![ports.gossip(d_slot)]).await;
    commit_on_any(&[&d, &w], "after", Duration::from_secs(60))
        .await
        .expect("D and W never led without the change, so there's nothing to notice");
    LostChange {
        l_slot,
        w_slot,
        d_slot,
        w,
        d,
    }
}

async fn holds(node: &FenceNode, key: &str) -> bool {
    node.council.desired_state().await.config.contains_key(key)
}

/// EXPERIMENT: the member that applied the lost change stops itself when it
/// returns, stays stopped after a restart, and the other two carry on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "experiment beside the wiped-voter probes; run with make test-wiped-voter-probes"]
async fn a_member_that_applied_a_replaced_change_stops_itself_and_stays_stopped() {
    assert!(cluster_tests_enabled(), "set RELIABURGER_CLUSTER_TESTS=1");
    let ports = FencePorts::lease();
    let LostChange {
        l_slot,
        w_slot,
        d_slot,
        w,
        d,
    } = council_that_lost_a_change(&ports, [25, 26, 27]).await;

    let started = Instant::now();
    let l = FenceNode::start(&ports, l_slot, vec![ports.gossip(d_slot)]).await;
    let noticed = wait_until(Duration::from_secs(60), || diverged(&l).is_some()).await;
    eprintln!(
        "experiment: L noticed {:?} after its start: {:?}",
        started.elapsed(),
        fence_state(&l)
    );
    assert!(noticed, "L never noticed");
    assert!(l.council.desired_state_linearizable().await.is_err());
    l.stop().await;

    let l = FenceNode::start(&ports, l_slot, vec![ports.gossip(d_slot)]).await;
    assert!(diverged(&l).is_some(), "the restart forgot it");
    assert!(
        commit_on_any(&[&d, &w], "without-l", Duration::from_secs(30))
            .await
            .is_some(),
        "D and W stopped as well"
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!holds(&l, "without-l").await, "L still replicates");
    assert!(
        holds(&l, "accepted").await,
        "L's copy of the change is gone"
    );
    assert_eq!((diverged(&d), diverged(&w)), (None, None));
    for node in [l, d, w] {
        node.stop().await;
    }
    for slot in [l_slot, w_slot, d_slot] {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
    }
}

/// EXPERIMENT: the other way round. W loses its data a second time and
/// meets L first, so L and W lead, with the change, while D is away with a
/// log of `d_writes` more entries. Then D returns. Returns who stopped
/// itself (L, W, D), and whether any two nodes still commit.
async fn l_leads_and_d_returns(slots: [usize; 3], d_writes: usize) -> ([bool; 3], bool) {
    assert!(cluster_tests_enabled(), "set RELIABURGER_CLUSTER_TESTS=1");
    let ports = FencePorts::lease();
    let LostChange {
        l_slot,
        w_slot,
        d_slot,
        w,
        d,
    } = council_that_lost_a_change(&ports, slots).await;
    for write in 0..d_writes {
        commit_on_any(&[&d, &w], &format!("d-{write}"), Duration::from_secs(20))
            .await
            .expect("D and W stopped committing");
    }
    w.stop().await;
    d.stop().await;
    forget_data_dir(w_slot);

    let l = FenceNode::start(&ports, l_slot, vec![ports.gossip(w_slot)]).await;
    let w = FenceNode::start(&ports, w_slot, vec![ports.gossip(l_slot)]).await;
    assert!(
        commit_on_any(&[&l, &w], "l-and-w", Duration::from_secs(60))
            .await
            .is_some(),
        "L and W never led"
    );
    assert!(holds(&w, "accepted").await, "W leads without the change");

    let started = Instant::now();
    let d = FenceNode::start(&ports, d_slot, vec![ports.gossip(l_slot)]).await;
    let nodes = [&l, &w, &d];
    wait_until(Duration::from_secs(60), || {
        nodes.iter().any(|node| diverged(node).is_some())
    })
    .await;
    eprintln!(
        "experiment: noticed {:?} after D's start",
        started.elapsed()
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    for (label, node) in ["L", "W", "D"].into_iter().zip(nodes) {
        let metrics = node.council.raft().metrics().borrow().clone();
        eprintln!(
            "experiment: {label}: {:?}, term {}, last log {:?}, {:?}",
            metrics.state,
            metrics.current_term,
            metrics.last_log_index,
            fence_state(node)
        );
    }
    let stopped = nodes.map(|node| diverged(node).is_some());
    let commits = commit_on_any(&nodes, "after-d", Duration::from_secs(30))
        .await
        .is_some();
    for node in [l, w, d] {
        node.stop().await;
    }
    for slot in [l_slot, w_slot, d_slot] {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
    }
    (stopped, commits)
}

/// D returns still holding its own leadership of the newest term: openraft
/// resumes it without an election, so nobody gets to refuse it a vote. The
/// two members that agree with each other both stop, though D's log is the
/// shorter one. Nothing is overwritten, but the council has no majority: a
/// person has to choose.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "experiment beside the wiped-voter probes; run with make test-wiped-voter-probes"]
async fn a_returning_rival_leader_stops_the_majority_that_has_the_change() {
    let outcome = l_leads_and_d_returns([28, 29, 30], 0).await;
    assert_eq!(outcome, ([true, true, false], false));
}

/// The same with a D that is well ahead: the append that gives it away then
/// starts in the middle of the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "experiment beside the wiped-voter probes; run with make test-wiped-voter-probes"]
async fn a_longer_rival_log_stops_the_majority_that_has_the_change() {
    let outcome = l_leads_and_d_returns([31, 32, 33], 40).await;
    assert_eq!(outcome, ([true, true, false], false));
}

/// PROBE, the other half: the leader stays up while a voter loses its data
/// directory and comes back under its name. `make test-wiped-voter-probes`
/// runs it (it is left out of `make test-cluster` by name too).
///
/// The leader has recorded how far that voter's log matched. The voter now
/// answers with an empty log, which Raft never expects of a voter.
/// openraft checks for it with a `debug_assert!` only ("follower log
/// reversion is not allowed"), so a debug build and a release build may
/// differ: run this in both. What should hold: the council keeps committing
/// writes, and the returned voter ends up with everything the council
/// accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "probe for the leader's side of a wiped voter; run with make test-wiped-voter-probes"]
async fn a_leader_keeps_serving_when_a_voter_returns_with_an_empty_data_directory() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    const SLOTS: [usize; 3] = [15, 16, 17];
    let id =
        |slot: usize| reliaburger::cluster::identity::raft_id_from_name(&format!("fence{slot}"));
    let ports = FencePorts::lease();
    for slot in SLOTS {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
        reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(slot)).unwrap();
    }
    let mut nodes = vec![
        FenceNode::start(&ports, SLOTS[0], Vec::new()).await,
        FenceNode::start(&ports, SLOTS[1], vec![ports.gossip(SLOTS[0])]).await,
        FenceNode::start(&ports, SLOTS[2], vec![ports.gossip(SLOTS[0])]).await,
    ];
    let all_ids: BTreeSet<u64> = SLOTS.iter().map(|slot| id(*slot)).collect();
    let formed = wait_until(Duration::from_secs(60), || {
        nodes.iter().all(|n| n.voters() == all_ids)
    })
    .await;
    assert!(formed, "the council never grew to three voters");
    for key in ["before-1", "before-2", "before-3"] {
        let refs: Vec<&FenceNode> = nodes.iter().collect();
        assert!(
            commit_on_any(&refs, key, Duration::from_secs(20))
                .await
                .is_some(),
            "the healthy council never committed {key}"
        );
    }
    // Every voter has the writes, so the leader has a match recorded for W.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let leader_id = nodes[0]
        .council
        .metrics()
        .borrow()
        .current_leader
        .expect("a council that commits has a leader");
    let leader_at = SLOTS
        .iter()
        .position(|slot| id(*slot) == leader_id)
        .expect("the leader is one of the three");
    let l_slot = SLOTS[leader_at];
    let l = nodes.remove(leader_at);
    let w = nodes.pop().unwrap();
    let other = nodes.pop().unwrap();
    let w_slot = SLOTS
        .iter()
        .copied()
        .find(|slot| fence_data_dir(*slot) == w.data_dir)
        .unwrap();
    let term_before = l.council.metrics().borrow().current_term;

    // W stops and loses its data directory. The council, two of three,
    // carries on without it.
    w.stop().await;
    std::fs::remove_dir_all(fence_data_dir(w_slot)).unwrap();
    reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(w_slot)).unwrap();
    assert!(
        commit_on_any(&[&l, &other], "while-away", Duration::from_secs(20))
            .await
            .is_some(),
        "two of three voters never committed a write"
    );

    // W comes back under its old name, empty.
    let w = FenceNode::start(&ports, w_slot, vec![ports.gossip(l_slot)]).await;
    let caught_up = {
        let mut caught_up = false;
        for _ in 0..600 {
            let state = w.council.desired_state().await;
            if state.config.contains_key("while-away") && state.config.contains_key("before-1") {
                caught_up = true;
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        caught_up
    };
    let still_serving = commit_on_any(&[&l, &other], "after", Duration::from_secs(20)).await;
    let l_metrics = l.council.metrics().borrow().clone();
    eprintln!(
        "probe: W caught up: {caught_up}; the council committed a write after W returned: {}; \
         L's state {:?}, leader {:?}, term {} (was {term_before}); W's last applied {:?}, W's \
         voters {:?}; L running error: {:?}",
        still_serving.is_some(),
        l_metrics.state,
        l_metrics.current_leader,
        l_metrics.current_term,
        w.council.metrics().borrow().last_applied,
        w.voters(),
        l_metrics.running_state,
    );

    w.stop().await;
    other.stop().await;
    l.stop().await;
    for slot in SLOTS {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
    }
    assert!(
        still_serving.is_some(),
        "the council stopped committing writes once a voter came back with an empty data \
         directory"
    );
    assert!(
        caught_up,
        "the voter that came back empty never got back what the council had accepted"
    );
}

/// The way to bring back a machine whose node held a council seat and lost
/// its data directory: under a NEW name. A new name is a new Raft id, so
/// the machine is a newcomer and not the voter it was. With the other two
/// voters up, it joins as a learner, catches up, and the leader swaps it
/// in for the dead voter; the old name is then no member at all, and
/// nothing the council accepted is lost.
///
/// As in the probes above, the fixture replaces the enrolment: there is no
/// join token and no certificate, and the machine starts on an empty data
/// directory, at its old address, with a seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "probe: plaintext at the old address, a debug build's leader panics; run with make test-wiped-voter-probes"]
async fn a_wiped_voter_enrolled_under_a_new_name_takes_the_dead_seat_and_nothing_is_lost() {
    a_wiped_voter_returns_under_a_new_name([18, 19, 20], None).await;
}

/// The same, with a new address as well as a new name: the newcomer
/// listens where the old voter never did, so nothing the leader sends to
/// the old voter's address can reach it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1; run with make test-wiped-voter-probes until the fix moves it into the cluster gate"]
async fn a_wiped_voter_enrolled_under_a_new_name_and_address_takes_the_dead_seat_and_nothing_is_lost()
 {
    a_wiped_voter_returns_under_a_new_name([21, 22, 23], Some(24)).await;
}

/// The body of the two tests above. `new_address` is the slot whose
/// address and data directory the newcomer uses; `None` is the wiped
/// voter's own.
#[allow(non_snake_case)]
async fn a_wiped_voter_returns_under_a_new_name(SLOTS: [usize; 3], new_address: Option<usize>) {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );
    let id =
        |slot: usize| reliaburger::cluster::identity::raft_id_from_name(&format!("fence{slot}"));
    let ports = FencePorts::lease();
    for slot in SLOTS {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
        reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(slot)).unwrap();
    }
    let mut nodes = vec![
        FenceNode::start(&ports, SLOTS[0], Vec::new()).await,
        FenceNode::start(&ports, SLOTS[1], vec![ports.gossip(SLOTS[0])]).await,
        FenceNode::start(&ports, SLOTS[2], vec![ports.gossip(SLOTS[0])]).await,
    ];
    let all_ids: BTreeSet<u64> = SLOTS.iter().map(|slot| id(*slot)).collect();
    let formed = wait_until(Duration::from_secs(60), || {
        nodes.iter().all(|n| n.voters() == all_ids)
    })
    .await;
    assert!(formed, "the council never grew to three voters");
    let refs: Vec<&FenceNode> = nodes.iter().collect();
    assert!(
        commit_on_any(&refs, "before", Duration::from_secs(20))
            .await
            .is_some(),
        "the healthy council never committed a write"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let leader_id = nodes[0]
        .council
        .metrics()
        .borrow()
        .current_leader
        .expect("a council that commits has a leader");
    let leader_at = SLOTS
        .iter()
        .position(|slot| id(*slot) == leader_id)
        .expect("the leader is one of the three");
    let l_slot = SLOTS[leader_at];
    let l = nodes.remove(leader_at);
    let w = nodes.pop().unwrap();
    let other = nodes.pop().unwrap();
    let w_slot = SLOTS
        .iter()
        .copied()
        .find(|slot| fence_data_dir(*slot) == w.data_dir)
        .unwrap();
    let old_id = id(w_slot);

    // The voter stops and loses its data directory. The other two accept a
    // change while it is away.
    w.stop().await;
    std::fs::remove_dir_all(fence_data_dir(w_slot)).unwrap();
    reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(w_slot)).unwrap();
    assert!(
        commit_on_any(&[&l, &other], "while-away", Duration::from_secs(20))
            .await
            .is_some(),
        "two of three voters never committed a write"
    );

    // The same machine comes back under a new name: a new Raft id.
    let new_name = format!("fence{w_slot}-again");
    let new_id = reliaburger::cluster::identity::raft_id_from_name(&new_name);
    assert_ne!(new_id, old_id);
    let newcomer_slot = new_address.unwrap_or(w_slot);
    if new_address.is_some() {
        let _ = std::fs::remove_dir_all(fence_data_dir(newcomer_slot));
        reliaburger::compatibility::ensure_state_compatible(&fence_data_dir(newcomer_slot))
            .unwrap();
    }
    let renamed =
        FenceNode::start_as(&ports, newcomer_slot, new_name, vec![ports.gossip(l_slot)]).await;

    // The leader's view of the voters, whenever it changes, until the
    // newcomer has the dead voter's seat.
    let kept: BTreeSet<u64> = all_ids
        .iter()
        .copied()
        .filter(|voter| *voter != old_id)
        .collect();
    let mut wanted = kept.clone();
    wanted.insert(new_id);
    let mut seen: Vec<BTreeSet<u64>> = Vec::new();
    // Seventy seconds: the dead window is thirty, and nextest stops a test
    // at two minutes, before its assertions could say what went wrong.
    let deadline = Instant::now() + Duration::from_secs(70);
    while Instant::now() < deadline {
        let voters = l.voters();
        if seen.last() != Some(&voters) {
            seen.push(voters.clone());
        }
        if voters == wanted && !l.members().contains(&old_id) {
            break;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    eprintln!(
        "new name: old id {old_id}, new id {new_id}; the leader's voter sets in order: {seen:?}; \
         its members now: {:?}",
        l.members()
    );
    let swapped = l.voters() == wanted && !l.members().contains(&old_id);

    // Nothing accepted is lost, and the council of three still commits.
    let after = commit_on_any(&[&l, &other], "after", Duration::from_secs(10)).await;
    let leader_metrics = l.council.metrics().borrow().clone();
    eprintln!(
        "new name: the old leader's Raft: state {:?}, leader {:?}, term {}, running {:?}; the \
         other voter's leader {:?}; the newcomer's leader {:?}, its applied {:?}, its members \
         {:?}",
        leader_metrics.state,
        leader_metrics.current_leader,
        leader_metrics.current_term,
        leader_metrics.running_state,
        other.council.metrics().borrow().current_leader,
        renamed.council.metrics().borrow().current_leader,
        renamed.council.metrics().borrow().last_applied,
        renamed.members(),
    );
    let mut has_all = false;
    for _ in 0..100 {
        let state = renamed.council.desired_state().await;
        has_all = ["before", "while-away", "after"]
            .iter()
            .all(|key| state.config.contains_key(*key));
        if has_all {
            break;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    let renamed_voters = renamed.voters();
    let leader_still = l.council.metrics().borrow().current_leader;

    renamed.stop().await;
    other.stop().await;
    l.stop().await;
    for slot in SLOTS.into_iter().chain(new_address) {
        let _ = std::fs::remove_dir_all(fence_data_dir(slot));
    }

    assert!(
        swapped,
        "the newcomer never took the dead voter's seat: the leader's voter sets were {seen:?}"
    );
    assert!(
        seen.iter().all(|voters| kept.is_subset(voters)),
        "a live voter lost its seat on the way: {seen:?}"
    );
    assert!(
        after.is_some(),
        "the council stopped committing after the swap"
    );
    assert!(
        has_all,
        "the newcomer doesn't have everything the council accepted"
    );
    assert_eq!(
        renamed_voters, wanted,
        "the newcomer's own view of the council"
    );
    // The leader never saw fewer than three voters: the dead seat was not
    // dropped before the newcomer had it. (While the change is in its
    // joint step the leader may report both, four in all.)
    assert!(
        seen.iter().all(|voters| voters.len() >= 3),
        "the council ran on two voters on the way: {seen:?}"
    );
    eprintln!("new name: the leader after the swap: {leader_still:?} (was {leader_id})");
}
