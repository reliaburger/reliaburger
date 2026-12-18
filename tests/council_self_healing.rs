//! Acceptance tests for council membership self-healing (Phase 12b.2,
//! findings H2/D2).
//!
//! An in-process cluster harness: real `CouncilNode`s over the in-memory
//! Raft router, with gossip faked through the reconciler's membership watch
//! channel so tests control exactly who looks alive and when. Gated behind
//! `RELIABURGER_CLUSTER_TESTS=1` because the hysteresis windows make each
//! test run for several seconds.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use reliaburger::cluster::runtime::{
    CouncilReconcilerConfig, spawn_council_reconciler_with_config,
};
use reliaburger::council::network::InMemoryRaftRouter;
use reliaburger::council::node::CouncilNode;
use reliaburger::council::types::RaftRequest;
use reliaburger::mustard::membership::MembershipSnapshot;

#[path = "support/cluster.rs"]
mod cluster_support;
use cluster_support::{
    NAMES, build_council, cluster_tests_enabled, heal_reconciler_config,
    initial_voter_leader_index, member, node_info, rid,
};

struct Harness {
    nodes: Vec<Arc<CouncilNode>>,
    router: InMemoryRaftRouter,
    membership_tx: watch::Sender<Vec<MembershipSnapshot>>,
    shutdown: CancellationToken,
}

impl Harness {
    /// Five council nodes on the in-memory router; the first three form the
    /// initial voter set, the last two are spares. Reconcilers run on every
    /// node, exactly as in production.
    async fn start() -> Self {
        Self::start_with(heal_reconciler_config()).await
    }

    /// As [`Harness::start`], with the reconcilers' hysteresis in `config`.
    async fn start_with(config: CouncilReconcilerConfig) -> Self {
        let (nodes, router) = build_council().await;

        let now = Instant::now();
        let snapshot: Vec<MembershipSnapshot> = (0..NAMES.len()).map(|i| member(i, now)).collect();
        let (membership_tx, membership_rx) = watch::channel(snapshot);

        let shutdown = CancellationToken::new();
        for (index, node) in nodes.iter().enumerate() {
            spawn_council_reconciler_with_config(
                Arc::clone(node),
                membership_rx.clone(),
                1,
                rid(index),
                node_info(index),
                config.clone(),
                shutdown.clone(),
            );
        }

        Self {
            nodes,
            router,
            membership_tx,
            shutdown,
        }
    }

    /// Index of the elected leader among the initial voters.
    async fn wait_for_leader(&self) -> usize {
        initial_voter_leader_index(&self.nodes)
            .await
            .expect("no leader elected within 5s")
    }

    fn voters_of(&self, index: usize) -> BTreeSet<u64> {
        self.nodes[index]
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect()
    }

    fn membership_nodes_of(&self, index: usize) -> BTreeSet<u64> {
        self.nodes[index]
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .nodes()
            .map(|(id, _)| *id)
            .collect()
    }

    /// Publish a gossip view containing exactly the given node indices.
    fn set_gossip(&self, alive: &[usize]) {
        let now = Instant::now();
        let snapshot: Vec<MembershipSnapshot> = alive.iter().map(|i| member(*i, now)).collect();
        self.membership_tx.send(snapshot).unwrap();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// How often `wait_until` re-checks its condition in this binary.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

async fn wait_until(timeout: Duration, cond: impl FnMut() -> bool) -> bool {
    cluster_support::wait_until(timeout, POLL_INTERVAL, cond).await
}

/// Kill one voter: within a bounded time the council is back to three
/// healthy voters (the older spare promoted, the dead voter evicted), the
/// cluster commits writes throughout, and the leader is never removed.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn killed_voter_is_replaced_by_healthy_spare() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let harness = Harness::start().await;
    let leader = harness.wait_for_leader().await;
    let leader_id = rid(leader);

    // Settle: with the council cap at 3 the spares must stay spares.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let initial: BTreeSet<u64> = (0..3).map(rid).collect();
    assert_eq!(harness.voters_of(leader), initial);

    // A writer that hammers the council for the whole exercise, and a
    // monitor that snapshots the voter set as membership changes land.
    let writer_node = Arc::clone(&harness.nodes[leader]);
    let writer_stop = CancellationToken::new();
    let writer = {
        let stop = writer_stop.clone();
        tokio::spawn(async move {
            let mut failures = 0u32;
            let mut writes = 0u32;
            while !stop.is_cancelled() {
                let request = RaftRequest::ConfigSet {
                    key: "heartbeat".to_string(),
                    value: writes.to_string(),
                };
                match writer_node.write(request).await {
                    Ok(_) => writes += 1,
                    Err(e) => {
                        eprintln!("write failed during self-healing: {e}");
                        failures += 1;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            (writes, failures)
        })
    };

    // Kill a non-leader voter: its Raft dies and gossip reaps it.
    let victim = if leader == 2 { 1 } else { 2 };
    harness.nodes[victim].shutdown().await.unwrap();
    let alive: Vec<usize> = (0..5).filter(|i| *i != victim).collect();
    harness.set_gossip(&alive);

    // The healed council: both survivors plus the older spare (node-4).
    let survivor = if victim == 2 { 1 } else { 2 };
    let expected: BTreeSet<u64> = BTreeSet::from([rid(0), rid(survivor), rid(3)]);

    let healed = wait_until(Duration::from_secs(15), || {
        // The leader keeps its seat through every intermediate config.
        let voters = harness.voters_of(leader);
        assert!(
            voters.contains(&leader_id),
            "leader {leader_id} removed mid-change: {voters:?}"
        );
        voters == expected
    })
    .await;
    assert!(
        healed,
        "council did not heal to {expected:?}; got {:?}",
        harness.voters_of(leader)
    );

    // The dead voter is gone entirely — not lingering as a learner.
    let evicted = wait_until(Duration::from_secs(5), || {
        !harness.membership_nodes_of(leader).contains(&rid(victim))
    })
    .await;
    assert!(evicted, "dead voter still in membership");

    // Leadership never moved.
    assert_eq!(
        harness.nodes[leader].current_leader().await,
        Some(leader_id)
    );

    // Writes flowed throughout the whole exercise.
    writer_stop.cancel();
    let (writes, failures) = writer.await.unwrap();
    assert!(writes > 0, "writer made no progress");
    assert_eq!(failures, 0, "writes failed during self-healing");

    // Sanity: every healed voter is someone gossip says is alive.
    assert!(
        expected
            .iter()
            .all(|id| alive.iter().any(|i| rid(*i) == *id))
    );
}

/// Kill a learner mid-catch-up: no voter-set change lands until a healthy
/// learner catches up, then the healthy spare completes the replacement.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn dead_learner_mid_catch_up_does_not_block_replacement() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    let harness = Harness::start().await;
    let leader = harness.wait_for_leader().await;
    let initial: BTreeSet<u64> = (0..3).map(rid).collect();

    // Cut node-4 (the preferred spare) off from the voters at the Raft
    // layer while gossip still sees it alive: it can be added as a learner
    // but can never catch up.
    for voter in 0..3 {
        harness.router.partition(rid(3), rid(voter)).await;
    }

    // Kill a non-leader voter.
    let victim = if leader == 2 { 1 } else { 2 };
    harness.nodes[victim].shutdown().await.unwrap();
    let alive: Vec<usize> = (0..5).filter(|i| *i != victim).collect();
    harness.set_gossip(&alive);

    // The lagging learner appears in the membership...
    let learner_added = wait_until(Duration::from_secs(10), || {
        harness.membership_nodes_of(leader).contains(&rid(3))
    })
    .await;
    assert!(learner_added, "replacement learner never added");

    // ...but the voter set must not change while it cannot catch up.
    let start = tokio::time::Instant::now();
    while tokio::time::Instant::now() < start + Duration::from_secs(3) {
        assert_eq!(
            harness.voters_of(leader),
            initial,
            "voter set changed with only a lagging learner available"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Now the lagging learner dies (drops out of gossip too). The healthy
    // spare node-5 takes over the replacement.
    let alive: Vec<usize> = alive.into_iter().filter(|i| *i != 3).collect();
    harness.set_gossip(&alive);

    let survivor = if victim == 2 { 1 } else { 2 };
    let expected: BTreeSet<u64> = BTreeSet::from([rid(0), rid(survivor), rid(4)]);
    let leader_id = rid(leader);
    let healed = wait_until(Duration::from_secs(15), || {
        let voters = harness.voters_of(leader);
        assert!(!voters.contains(&rid(3)), "lagging learner was promoted");
        assert!(voters.contains(&leader_id), "leader removed mid-change");
        voters == expected
    })
    .await;
    assert!(
        healed,
        "council did not heal to {expected:?}; got {:?}",
        harness.voters_of(leader)
    );

    // Both the dead voter and the dead learner are evicted entirely.
    let cleaned = wait_until(Duration::from_secs(5), || {
        let nodes = harness.membership_nodes_of(leader);
        !nodes.contains(&rid(victim)) && !nodes.contains(&rid(3))
    })
    .await;
    assert!(cleaned, "dead voter or dead learner still in membership");
}

/// A node flapping inside the hysteresis window causes no membership churn:
/// no eviction, no learner added, voter set untouched.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn flapping_node_inside_window_causes_no_churn() {
    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    // A dead window far wider than a flap. With the usual 600 ms, a 150 ms
    // sleep that a busy host overran by half a second turned a blip into a
    // death, and the churn the test looks for was real (#2955).
    let mut config = heal_reconciler_config();
    config.selection.dead_window = Duration::from_secs(10);
    let harness = Harness::start_with(config).await;
    let leader = harness.wait_for_leader().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let initial: BTreeSet<u64> = (0..3).map(rid).collect();
    assert_eq!(harness.voters_of(leader), initial);
    assert_eq!(harness.membership_nodes_of(leader), initial);

    // Flap a non-leader voter: gone from gossip for 150ms at a time, well
    // inside the dead window. Its Raft stays up — this is a gossip blip, not
    // a real death.
    let flapper = if leader == 2 { 1 } else { 2 };
    let without: Vec<usize> = (0..5).filter(|i| *i != flapper).collect();
    for _ in 0..6 {
        harness.set_gossip(&without);
        tokio::time::sleep(Duration::from_millis(150)).await;
        harness.set_gossip(&[0, 1, 2, 3, 4]);
        tokio::time::sleep(Duration::from_millis(150)).await;

        // No churn at any point: same voters, no learners added.
        assert_eq!(harness.voters_of(leader), initial, "voter churn on flap");
        assert_eq!(
            harness.membership_nodes_of(leader),
            initial,
            "learner added for a flapping voter"
        );
    }
}

/// D12 (#694): a two-node cluster forms a one-voter council, not two
/// voters that would each be needed for quorum. Losing the node that isn't
/// the voter costs nothing: the voter keeps leading and committing alone.
#[tokio::test]
#[ignore = "requires RELIABURGER_CLUSTER_TESTS=1 and a multi-core host; run with make test-cluster"]
async fn two_node_cluster_survives_losing_the_non_voter() {
    use reliaburger::council::log_store::MemLogStore;
    use reliaburger::council::network::InMemoryRaftNetworkFactory;
    use reliaburger::council::state_machine::CouncilStateMachine;

    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    // Two council nodes on the in-memory router; node-1 bootstraps alone,
    // as the first node of a fresh cluster does.
    let router = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    for index in 0..2 {
        let node = CouncilNode::new(
            rid(index),
            cluster_support::fast_council_config(),
            InMemoryRaftNetworkFactory::new(rid(index), router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(rid(index), &node).await;
        nodes.push(Arc::new(node));
    }
    nodes[0]
        .initialize(std::collections::BTreeMap::from([(rid(0), node_info(0))]))
        .await
        .unwrap();

    // Gossip sees both nodes, warm, for the whole settle period.
    let now = Instant::now();
    let (membership_tx, membership_rx) = watch::channel(vec![member(0, now), member(1, now)]);
    let shutdown = CancellationToken::new();
    for (index, node) in nodes.iter().enumerate() {
        spawn_council_reconciler_with_config(
            Arc::clone(node),
            membership_rx.clone(),
            1,
            rid(index),
            node_info(index),
            heal_reconciler_config(),
            shutdown.clone(),
        );
    }

    // Many reconciler ticks later, the council is still the one voter.
    let voters = |node: &CouncilNode| -> BTreeSet<u64> {
        node.metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect()
    };
    let start = tokio::time::Instant::now();
    while tokio::time::Instant::now() < start + Duration::from_secs(3) {
        assert_eq!(
            voters(&nodes[0]),
            BTreeSet::from([rid(0)]),
            "a two-node cluster grew an even council"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The other node is a learner, so it has the replicated state (an mTLS
    // node's API waits for the tokens in it, #1477).
    let members: BTreeSet<u64> = nodes[0]
        .metrics()
        .borrow()
        .membership_config
        .membership()
        .nodes()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        members,
        BTreeSet::from([rid(0), rid(1)]),
        "the second node never joined as a learner"
    );

    // The non-voter dies: its Raft stops and gossip drops it.
    nodes[1].shutdown().await.unwrap();
    membership_tx.send(vec![member(0, Instant::now())]).unwrap();

    // The voter still commits, alone.
    for index in 0..5 {
        let write = nodes[0].write(RaftRequest::ConfigSet {
            key: format!("after-loss-{index}"),
            value: "ok".to_string(),
        });
        let result = tokio::time::timeout(Duration::from_secs(2), write).await;
        assert!(
            matches!(result, Ok(Ok(_))),
            "the voter stopped committing once the other node died: {result:?}"
        );
    }
    assert_eq!(nodes[0].current_leader().await, Some(rid(0)));
    shutdown.cancel();
}

/// #1524: a voter replaced while it was down comes back with its old Raft
/// state, which still lists it as a voter and holds a higher term from the
/// campaigns it lost. The reconciler adds it back as a learner, and the
/// leader then replicates to it. That must not cost the cluster its leader:
/// leadership and the leader's term stay where they were, and the returning
/// node ends up a learner, not a voter.
///
/// Before #1524's fix it failed every time: the returning node campaigned
/// while it was out of gossip, and its higher term deposed the leader as
/// soon as the leader replicated to it. Now it starts with its elections
/// held, and the leader's first AppendEntries ends the hold.
#[tokio::test]
#[ignore = "run with make test-cluster"]
async fn a_replaced_voter_coming_back_joins_as_a_learner_without_an_election() {
    use reliaburger::council::log_store::MemLogStore;
    use reliaburger::council::network::InMemoryRaftNetworkFactory;
    use reliaburger::council::state_machine::CouncilStateMachine;

    assert!(
        cluster_tests_enabled(),
        "set RELIABURGER_CLUSTER_TESTS=1 on a provisioned multi-core host"
    );

    // Four live nodes and a cap of five: the council stays at three voters
    // (the largest odd number four nodes allow) and node-4 waits as a
    // learner, so a returning node has room to be added back.
    let mut config = heal_reconciler_config();
    config.selection.max_council_size = 5;
    let live = 4;
    let router = InMemoryRaftRouter::new();
    let mut stores = Vec::new();
    let mut nodes = Vec::new();
    for index in 0..live {
        let store = MemLogStore::new();
        // The live nodes get elections of a second or two: the test asserts
        // none happens, and a heartbeat a busy host held up for 200 ms would
        // start one legitimately with the fast timings (#2955). The returning
        // node keeps the fast ones below, so the two seconds it spends out of
        // gossip are still several of its election timeouts.
        let node = CouncilNode::new(
            rid(index),
            cluster_support::stable_council_config(),
            InMemoryRaftNetworkFactory::new(rid(index), router.clone()),
            store.clone(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(rid(index), &node).await;
        stores.push(store);
        nodes.push(Arc::new(node));
    }
    let initial: std::collections::BTreeMap<u64, _> =
        (0..3).map(|index| (rid(index), node_info(index))).collect();
    nodes[0].initialize(initial).await.unwrap();

    let gossip = |alive: &[usize]| -> Vec<MembershipSnapshot> {
        let now = Instant::now();
        alive.iter().map(|index| member(*index, now)).collect()
    };
    let everyone: Vec<usize> = (0..live).collect();
    let (membership_tx, membership_rx) = watch::channel(gossip(&everyone));
    let shutdown = CancellationToken::new();
    for (index, node) in nodes.iter().enumerate() {
        spawn_council_reconciler_with_config(
            Arc::clone(node),
            membership_rx.clone(),
            1,
            rid(index),
            node_info(index),
            config.clone(),
            shutdown.clone(),
        );
    }
    let voters_of = |node: &CouncilNode| -> BTreeSet<u64> {
        node.metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect()
    };
    let members_of = |node: &CouncilNode| -> BTreeSet<u64> {
        node.metrics()
            .borrow()
            .membership_config
            .membership()
            .nodes()
            .map(|(id, _)| *id)
            .collect()
    };

    let leader = initial_voter_leader_index(&nodes)
        .await
        .expect("no leader elected within 5s");
    let leader_id = rid(leader);
    let spare_learner = wait_until(Duration::from_secs(10), || {
        members_of(&nodes[leader]).contains(&rid(3))
    })
    .await;
    assert!(spare_learner, "node-4 never joined as a learner");

    // Kill a voter that isn't the leader. The spare takes its seat.
    let victim = if leader == 2 { 1 } else { 2 };
    nodes[victim].shutdown().await.unwrap();
    let without: Vec<usize> = everyone.iter().copied().filter(|i| *i != victim).collect();
    membership_tx.send(gossip(&without)).unwrap();
    let healed = wait_until(Duration::from_secs(15), || {
        let voters = voters_of(&nodes[leader]);
        voters.contains(&rid(3))
            && !voters.contains(&rid(victim))
            && !members_of(&nodes[leader]).contains(&rid(victim))
    })
    .await;
    assert!(
        healed,
        "the dead voter wasn't replaced; voters {:?}",
        voters_of(&nodes[leader])
    );
    let term_before = nodes[leader].metrics().borrow().current_term;

    // Bring the old voter back with its log, its vote and its old view of
    // the membership, which still names it a voter.
    let returned = Arc::new(
        CouncilNode::new(
            rid(victim),
            cluster_support::fast_council_config(),
            InMemoryRaftNetworkFactory::new(rid(victim), router.clone()),
            stores[victim].clone(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap(),
    );
    assert!(
        returned.elections_held_on_return(),
        "the returning node didn't hold its elections"
    );
    // Its own gossip view names the live leader, as a returning node's does
    // once gossip has caught up, though the others don't see it yet.
    returned.report_gossip_leader(true);
    router.register(rid(victim), &returned).await;
    spawn_council_reconciler_with_config(
        Arc::clone(&returned),
        membership_rx.clone(),
        1,
        rid(victim),
        node_info(victim),
        config.clone(),
        shutdown.clone(),
    );
    // Out of the others' gossip for several election timeouts, as a node is
    // in the seconds before gossip sees it again. Before the fix it
    // campaigned within one, raising its term past the leader's.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        returned.metrics().borrow().current_term,
        term_before,
        "the returning node campaigned while it held its elections"
    );
    membership_tx.send(gossip(&everyone)).unwrap();

    // Watch for long enough to see it added back and replicated to, and
    // for any election it would force to land.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut rejoined = false;
    while tokio::time::Instant::now() < deadline {
        let metrics = nodes[leader].metrics().borrow().clone();
        assert_eq!(
            metrics.current_leader,
            Some(leader_id),
            "leadership moved when the replaced voter came back"
        );
        assert_eq!(
            metrics.current_term, term_before,
            "the leader's term moved when the replaced voter came back"
        );
        rejoined |= members_of(&nodes[leader]).contains(&rid(victim));
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    assert!(rejoined, "the returning node was never added back");
    assert!(
        !voters_of(&nodes[leader]).contains(&rid(victim)),
        "the returning node got its vote back: {:?}",
        voters_of(&nodes[leader])
    );
    assert!(
        returned.leader_contact().heard() && !returned.elections_held_on_return(),
        "the leader's replication didn't end the returning node's hold"
    );

    shutdown.cancel();
    for node in nodes.iter().chain(std::iter::once(&returned)) {
        let _ = node.shutdown().await;
    }
}
