//! 10,000-member deterministic gossip scale acceptance.
//!
//! A real 10,000-node deployment distributes one membership table per
//! machine. Allocating all 100 million membership records in one test process
//! measures a laptop pretending to be a datacentre, not the protocol. The
//! Criterion suites retain full multi-node convergence coverage through 1,000
//! nodes; this test exercises the per-node 10,000-member invariant through the
//! real message handler and dissemination queue.
//!
//! It runs in about a second in a debug build, so it is part of `make test`.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::Instant;

use reliaburger::meat::NodeId;
use reliaburger::mustard::{
    GossipConfig, GossipMessage, GossipPayload, InMemoryNetwork, InMemoryTransport,
    MAX_PIGGYBACK_UPDATES, MAX_SYNC_DATAGRAMS, MAX_SYNC_ENTRIES, MembershipUpdate, MustardNode,
    MustardTransport, NodeState,
};

#[path = "../benches/support/gossip.rs"]
mod gossip_support;

fn address(index: usize) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], index as u16 + 1_024))
}

#[tokio::test]
async fn seeded_simulation_converges_without_a_sentinel_result() {
    let mut simulation = gossip_support::GossipSimulation::new(25).await;
    let rounds = simulation.converge(2_000).await.unwrap();
    assert!(rounds > 0);
}

/// One node holding a 10,000-member table, learnt through the real message
/// handler from datagrams sent by `n1` at `address(1)`.
async fn observer_with_members(
    network: &InMemoryNetwork,
    cluster_size: usize,
) -> MustardNode<InMemoryTransport> {
    observer_with_config(network, cluster_size, GossipConfig::default()).await
}

/// [`observer_with_members`] with its own gossip config.
async fn observer_with_config(
    network: &InMemoryNetwork,
    cluster_size: usize,
    config: GossipConfig,
) -> MustardNode<InMemoryTransport> {
    let transport = network.register(address(0)).await;
    let mut observer = MustardNode::new(NodeId::new("n0"), address(0), config, transport);

    let updates: Vec<_> = (1..cluster_size)
        .map(|index| MembershipUpdate {
            node_id: NodeId::new(format!("n{index}")),
            address: address(index),
            state: NodeState::Alive,
            incarnation: 1,
        })
        .collect();

    for chunk in updates.chunks(MAX_PIGGYBACK_UPDATES) {
        observer
            .handle_message(
                address(1),
                GossipMessage::new(
                    NodeId::new("n1"),
                    1,
                    GossipPayload::Ping {
                        updates: chunk.to_vec(),
                    },
                ),
            )
            .await;
    }
    observer
}

#[tokio::test]
async fn one_node_handles_10k_member_protocol_state() {
    let cluster_size = 10_000;
    let network = InMemoryNetwork::new();

    let ingest_started = Instant::now();
    let mut observer = observer_with_members(&network, cluster_size).await;
    let ingest_elapsed = ingest_started.elapsed();

    assert_eq!(observer.membership.len(), cluster_size);
    let (probe, _) = observer
        .pick_probe_target()
        .expect("a 10,000-member table has a probe target");
    assert_ne!(probe, NodeId::new("n0"));

    let dissemination_started = Instant::now();
    let mut selected_nodes = HashSet::with_capacity(cluster_size - 1);
    let mut batches = 0;
    while selected_nodes.len() < cluster_size - 1 {
        let batch = observer.dissemination.select_updates();
        assert!(!batch.is_empty(), "updates expired before first broadcast");
        assert!(batch.len() <= MAX_PIGGYBACK_UPDATES);
        selected_nodes.extend(batch.into_iter().map(|update| update.node_id));
        batches += 1;
        assert!(
            batches <= cluster_size * MAX_PIGGYBACK_UPDATES,
            "dissemination did not expose every member in bounded batches"
        );
    }

    eprintln!(
        "one node ingested {cluster_size} members in {ingest_elapsed:.1?}; first dissemination of every update took {:.1?} across {batches} batches",
        dissemination_started.elapsed()
    );
}

/// #2442: a node joining a 10,000-member cluster used to need on the
/// order of 10,000 / 64 exchanges at the 10 s anti-entropy interval. A
/// request that says it knows almost nobody is answered with pages of the
/// whole table, so it takes ceil(10,000 / 512) exchanges, one per protocol
/// period, to see every member.
#[tokio::test]
async fn a_joiner_sees_a_10k_member_cluster_in_twenty_exchanges() {
    let cluster_size = 10_000;
    let network = InMemoryNetwork::new();
    let config = GossipConfig {
        protocol_interval: std::time::Duration::from_millis(2),
        ..GossipConfig::default()
    };
    let joiner = network.register(address(cluster_size + 1)).await;
    let mut observer = observer_with_config(&network, cluster_size, config).await;
    let mut seen = HashSet::with_capacity(cluster_size);
    let mut exchanges = 0;
    while seen.len() < cluster_size {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        observer
            .handle_message(
                address(cluster_size + 1),
                GossipMessage::new(
                    NodeId::new("joiner"),
                    1,
                    GossipPayload::Sync {
                        entries: vec![],
                        floors: vec![],
                        wants_reply: true,
                        known_members: seen.len() as u32,
                    },
                ),
            )
            .await;
        while let Some((_, reply)) = joiner.try_recv() {
            seen.extend(
                reply
                    .payload
                    .updates()
                    .iter()
                    .map(|update| update.node_id.clone()),
            );
        }
        exchanges += 1;
        assert!(
            exchanges <= 20,
            "{exchanges} exchanges taught the joiner {} of {cluster_size} members",
            seen.len()
        );
    }
    eprintln!("a joiner saw all {cluster_size} members in {exchanges} exchanges");
}

/// `run` publishes the membership after every datagram (#2439). With
/// 10,000 members, datagrams that change nothing must not rebuild the
/// snapshot: nothing is sent on either watch.
#[tokio::test]
async fn datagrams_that_change_nothing_publish_nothing_at_10k_members() {
    let network = InMemoryNetwork::new();
    let mut observer = observer_with_members(&network, 10_000).await;
    let (members, mut members_rx) = tokio::sync::watch::channel(Vec::new());
    observer.set_membership_watch(members);
    let (roster, mut roster_rx) = tokio::sync::watch::channel(Vec::new());
    observer.set_roster_watch(roster);
    observer.publish_membership();
    assert_eq!(members_rx.borrow_and_update().len(), 10_000);
    roster_rx.mark_unchanged();

    let started = Instant::now();
    for _ in 0..1_000 {
        observer
            .handle_message(
                address(1),
                GossipMessage::new(
                    NodeId::new("n1"),
                    1,
                    GossipPayload::Ping { updates: vec![] },
                ),
            )
            .await;
        observer.publish_membership();
    }
    eprintln!(
        "1,000 datagrams with the publish step at 10,000 members took {:.1?}",
        started.elapsed()
    );
    assert!(!members_rx.has_changed().unwrap());
    assert!(!roster_rx.has_changed().unwrap());
}

/// Anti-entropy must not undo the per-node bound: however large the table,
/// one push-pull reply is at most `MAX_SYNC_DATAGRAMS` datagrams of at most
/// `MAX_PIGGYBACK_UPDATES` entries, and successive exchanges rotate through
/// the table so every member still goes out.
#[tokio::test]
async fn push_pull_with_10k_members_is_bounded_and_sweeps_the_table() {
    let cluster_size = 10_000;
    let network = InMemoryNetwork::new();
    let requester = network.register(address(1)).await;
    let mut observer = observer_with_members(&network, cluster_size).await;
    // Discard the ACKs to the ingest PINGs.
    while requester.try_recv().is_some() {}

    let most_exchanges = cluster_size.div_ceil(MAX_SYNC_ENTRIES);
    let mut seen = HashSet::with_capacity(cluster_size);
    let mut exchanges = 0;
    while seen.len() < cluster_size {
        observer
            .handle_message(
                address(1),
                GossipMessage::new(
                    NodeId::new("n1"),
                    1,
                    GossipPayload::Sync {
                        entries: vec![],
                        floors: vec![],
                        wants_reply: true,
                        // A member in steady state, not a joiner.
                        known_members: cluster_size as u32,
                    },
                ),
            )
            .await;
        let mut datagrams = 0;
        while let Some((_, reply)) = requester.try_recv() {
            assert!(reply.payload.updates().len() <= MAX_PIGGYBACK_UPDATES);
            seen.extend(
                reply
                    .payload
                    .updates()
                    .iter()
                    .map(|update| update.node_id.clone()),
            );
            datagrams += 1;
        }
        assert!(
            (1..=MAX_SYNC_DATAGRAMS).contains(&datagrams),
            "one exchange sent {datagrams} datagrams"
        );
        exchanges += 1;
        assert!(
            exchanges <= most_exchanges,
            "{exchanges} exchanges covered only {} of {cluster_size} members",
            seen.len()
        );
    }
    eprintln!("{exchanges} bounded push-pull replies swept all {cluster_size} members");
}

/// How many protocol rounds a healthy node's refutation takes to reach
/// every live member while each of them still has a correlated failure's
/// `Dead` rumours to send (#2441).
///
/// `cluster_size` nodes all know each other; `dead` of them died together,
/// so every survivor holds them `Dead` with a full broadcast budget queued.
/// Node `h` was suspected at incarnation 1 and refutes. Each round, every
/// survivor sends one PING to a peer chosen from `seed`, and every PING is
/// answered with an ACK, each carrying what the sender's queue selects.
async fn rounds_for_a_refutation_behind_a_failure_backlog(
    cluster_size: usize,
    dead: usize,
    seed: u64,
) -> Option<usize> {
    let network = InMemoryNetwork::new();
    let names: Vec<NodeId> = (0..cluster_size)
        .map(|index| NodeId::new(format!("n{index}")))
        .collect();
    let survivors = cluster_size - dead;
    let mut nodes = Vec::with_capacity(survivors);
    for (index, name) in names.iter().enumerate().take(survivors) {
        let transport = network.register(address(index)).await;
        let mut node = MustardNode::new(
            name.clone(),
            address(index),
            GossipConfig::default(),
            transport,
        );
        let now = Instant::now();
        for (peer, peer_name) in names.iter().enumerate() {
            if peer != index {
                node.membership.add_node(
                    peer_name.clone(),
                    address(peer),
                    1,
                    std::collections::BTreeMap::new(),
                    now,
                );
            }
        }
        for (peer, peer_name) in names.iter().enumerate().skip(survivors) {
            node.membership.declare_dead(peer_name);
            node.dissemination.enqueue(
                MembershipUpdate {
                    node_id: peer_name.clone(),
                    address: address(peer),
                    state: NodeState::Dead,
                    incarnation: 1,
                },
                cluster_size,
            );
        }
        nodes.push(node);
    }
    // Node 0 is `h`. Everyone holds it Suspect; it hears the claim and
    // refutes to incarnation 2.
    let h = names[0].clone();
    for node in nodes.iter_mut().skip(1) {
        node.membership.suspect(&h);
    }
    let claim = GossipMessage::new(
        names[1].clone(),
        1,
        GossipPayload::Ping {
            updates: vec![MembershipUpdate {
                node_id: h.clone(),
                address: address(0),
                state: NodeState::Suspect,
                incarnation: 1,
            }],
        },
    );
    nodes[0].handle_message(address(1), claim).await;
    assert_eq!(nodes[0].incarnation, 2);
    while nodes[1].transport.try_recv().is_some() {}

    let mut state = seed;
    for round in 1..=200 {
        for (index, node) in nodes.iter_mut().enumerate() {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let mut target = (state >> 33) as usize % (survivors - 1);
            if target >= index {
                target += 1;
            }
            let ping = GossipMessage::new(
                node.node_id.clone(),
                node.incarnation,
                GossipPayload::Ping {
                    updates: node.dissemination.select_updates(),
                },
            );
            node.transport.send(address(target), &ping).await.unwrap();
        }
        // PINGs, then the ACKs they draw.
        for _ in 0..2 {
            for node in nodes.iter_mut() {
                while let Some((from, message)) = node.transport.try_recv() {
                    node.handle_message(from, message).await;
                }
            }
        }
        let everyone_heard = nodes.iter().skip(1).all(|node| {
            node.membership
                .get(&h)
                .is_some_and(|member| member.state == NodeState::Alive && member.incarnation == 2)
        });
        if everyone_heard {
            return Some(round);
        }
    }
    None
}

/// #2441: a refutation relayed by a peer used to wait behind every queued
/// `Dead` there, so after a correlated failure it reached the cluster only
/// as fast as the refuting node could ping, while the suspicion timers ran.
/// It has to beat the 5 s suspicion timeout: ten 500 ms rounds.
#[tokio::test]
async fn a_refutation_outruns_a_correlated_failures_backlog() {
    for seed in [1, 2, 3] {
        let rounds = rounds_for_a_refutation_behind_a_failure_backlog(300, 30, seed).await;
        eprintln!("seed {seed}: refutation reached every survivor in {rounds:?} rounds");
        assert!(
            rounds.is_some_and(|rounds| rounds <= 10),
            "seed {seed}: the refutation took {rounds:?} rounds, past the suspicion timeout"
        );
    }
}

/// How many protocol rounds it takes, after `dead` of `cluster_size` nodes
/// die together, for every survivor to hold every one of them down (#2605).
///
/// Every node knows every other. For each dead node one survivor, chosen
/// from `seed`, has just suspected it, as a failed probe does: it holds the
/// node `Suspect` and has queued the rumour. Each round every survivor
/// PINGs a random survivor, and every PING draws an ACK, each carrying what
/// the sender's queue selects. No suspicion timer runs, so this times the
/// rumours alone.
async fn rounds_until_a_correlated_failure_is_known(
    cluster_size: usize,
    dead: usize,
    seed: u64,
) -> Option<usize> {
    let network = InMemoryNetwork::new();
    let names: Vec<NodeId> = (0..cluster_size)
        .map(|index| NodeId::new(format!("n{index}")))
        .collect();
    let survivors = cluster_size - dead;
    let mut nodes = Vec::with_capacity(survivors);
    for (index, name) in names.iter().enumerate().take(survivors) {
        let transport = network.register(address(index)).await;
        let mut node = MustardNode::new(
            name.clone(),
            address(index),
            GossipConfig::default(),
            transport,
        );
        let now = Instant::now();
        for (peer, peer_name) in names.iter().enumerate() {
            if peer != index {
                node.membership.add_node(
                    peer_name.clone(),
                    address(peer),
                    1,
                    std::collections::BTreeMap::new(),
                    now,
                );
            }
        }
        nodes.push(node);
    }
    let mut state = seed;
    let mut next = |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % bound
    };
    for (peer, peer_name) in names.iter().enumerate().skip(survivors) {
        let detector = &mut nodes[next(survivors)];
        detector.membership.suspect(peer_name);
        detector.dissemination.enqueue(
            MembershipUpdate {
                node_id: peer_name.clone(),
                address: address(peer),
                state: NodeState::Suspect,
                incarnation: 1,
            },
            cluster_size,
        );
    }
    let down = &names[survivors..];
    for round in 1..=400 {
        for (index, node) in nodes.iter_mut().enumerate() {
            let mut target = next(survivors - 1);
            if target >= index {
                target += 1;
            }
            let ping = GossipMessage::new(
                node.node_id.clone(),
                node.incarnation,
                GossipPayload::Ping {
                    updates: node.dissemination.select_updates(),
                },
            );
            node.transport.send(address(target), &ping).await.unwrap();
        }
        // PINGs, then the ACKs they draw.
        for _ in 0..2 {
            for node in nodes.iter_mut() {
                while let Some((from, message)) = node.transport.try_recv() {
                    node.handle_message(from, message).await;
                }
            }
        }
        let everyone_knows = nodes.iter().all(|node| {
            down.iter().all(|name| {
                node.membership
                    .get(name)
                    .is_none_or(|member| member.state != NodeState::Alive)
            })
        });
        if everyone_knows {
            return Some(round);
        }
    }
    None
}

/// #2605: after a tenth of a cluster fails together, every survivor holds
/// every failed node down within twelve rounds (six seconds). With eight
/// slots a datagram for thirty fresh failure rumours, 300 nodes took 20 to
/// 24 rounds; a single failure takes about eight at 1,000 nodes.
#[tokio::test]
async fn a_correlated_failure_reaches_every_survivor_within_twelve_rounds() {
    for seed in [1, 2, 3] {
        let rounds = rounds_until_a_correlated_failure_is_known(300, 30, seed).await;
        eprintln!("seed {seed}: every survivor held all 30 down after {rounds:?} rounds");
        assert!(
            rounds.is_some_and(|rounds| rounds <= 12),
            "seed {seed}: the failure news took {rounds:?} rounds"
        );
    }
}
