/// Gossip protocol benchmarks.
///
/// Measures SWIM protocol performance at different scales:
/// - Single message send/recv throughput via InMemoryTransport
/// - Single gossip round (PING + process + ACK)
/// - Rounds to convergence for varying cluster sizes
use std::net::SocketAddr;
use std::time::Instant;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use reliaburger::meat::NodeId;
use reliaburger::mustard::{
    DisseminationQueue, GossipConfig, GossipMessage, GossipPayload, InMemoryNetwork,
    InMemoryTransport, MembershipUpdate, MustardNode, MustardTransport, NodeState,
};

#[path = "support/gossip.rs"]
mod gossip_support;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn fast_config() -> GossipConfig {
    GossipConfig {
        protocol_interval: std::time::Duration::from_millis(50),
        probe_timeout: std::time::Duration::from_millis(20),
        suspicion_timeout: std::time::Duration::from_millis(100),
        indirect_probe_count: 2,
        cleanup_timeout: std::time::Duration::from_secs(60),
        push_pull_interval: std::time::Duration::from_millis(500),
    }
}

/// Benchmark raw InMemoryTransport send + recv throughput.
fn bench_transport_throughput(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();

    c.bench_function("transport_send_recv", |b| {
        b.iter_custom(|iters| {
            rt.block_on(async {
                let net = InMemoryNetwork::new();
                let t1 = net.register(addr(1)).await;
                let t2 = net.register(addr(2)).await;

                use reliaburger::mustard::MustardTransport;
                let msg = GossipMessage::new(
                    NodeId::new("sender"),
                    1,
                    GossipPayload::Ping { updates: vec![] },
                );

                let start = Instant::now();
                for _ in 0..iters {
                    t1.send(addr(2), &msg).await.unwrap();
                    t2.recv().await.unwrap();
                }
                start.elapsed()
            })
        });
    });
}

/// Benchmark a single gossip round: one node sends PING, other
/// processes it and sends ACK, first node processes ACK.
fn bench_single_gossip_round(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();

    c.bench_function("single_gossip_round", |b| {
        b.iter_custom(|iters| {
            rt.block_on(async {
                let net = InMemoryNetwork::new();
                let t1 = net.register(addr(1)).await;
                let t2 = net.register(addr(2)).await;

                let mut node1: MustardNode<InMemoryTransport> =
                    MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
                let mut node2: MustardNode<InMemoryTransport> =
                    MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);

                node1.add_seed(NodeId::new("n2"), addr(2));
                node2.add_seed(NodeId::new("n1"), addr(1));

                let start = Instant::now();
                for _ in 0..iters {
                    // n1 sends PING
                    let updates = node1.dissemination.select_updates();
                    let ping = GossipMessage::new(
                        node1.node_id.clone(),
                        node1.incarnation,
                        GossipPayload::Ping { updates },
                    );
                    node1.transport.send(addr(2), &ping).await.unwrap();

                    // n2 processes PING (sends ACK internally)
                    let (from, msg) = node2.transport.try_recv().unwrap();
                    node2.handle_message(from, msg).await;

                    // n1 processes ACK
                    let (from, msg) = node1.transport.try_recv().unwrap();
                    node1.handle_message(from, msg).await;
                }
                start.elapsed()
            })
        });
    });
}

/// Benchmark end-to-end convergence separately from cluster allocation.
fn bench_convergence(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();

    let mut setup = c.benchmark_group("gossip_setup");
    setup.sample_size(10);
    setup.measurement_time(std::time::Duration::from_secs(5));
    for &size in &[25, 100, 250] {
        setup.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, &size| {
            b.iter(|| rt.block_on(gossip_support::GossipSimulation::new(size)));
        });
    }
    setup.finish();

    let mut group = c.benchmark_group("gossip_convergence_end_to_end");
    group.sample_size(10);
    group.measurement_time(std::time::Duration::from_secs(5));
    for &size in &[5, 10, 25, 50, 100, 250] {
        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, &size| {
            b.iter(|| {
                rt.block_on(async {
                    let mut simulation = gossip_support::GossipSimulation::new(size).await;
                    simulation
                        .converge(2_000)
                        .await
                        .unwrap_or_else(|error| panic!("{error}"))
                })
            });
        });
    }
    group.finish();
}

/// Measure dissemination queue throughput: enqueue + select cycles.
fn bench_dissemination_queue(c: &mut Criterion) {
    c.bench_function("dissemination_enqueue_select", |b| {
        b.iter(|| {
            let mut queue = DisseminationQueue::new();
            // Enqueue 20 updates
            for i in 0..20 {
                queue.enqueue(
                    MembershipUpdate {
                        node_id: NodeId::new(format!("n{i}")),
                        address: addr(9000 + i),
                        state: if i % 3 == 0 {
                            NodeState::Suspect
                        } else {
                            NodeState::Alive
                        },
                        incarnation: 1,
                    },
                    100,
                );
            }
            // Select until empty
            let mut total = 0;
            loop {
                let batch = queue.select_updates();
                if batch.is_empty() {
                    break;
                }
                total += batch.len();
            }
            total
        });
    });
}

/// The per-datagram cost of `run`'s loop body with both membership
/// watches wired, as in production: handle one PING that changes nothing,
/// then publish (#2439). Before the version check, each publish rebuilt,
/// digested and sorted two full snapshots of the table.
fn bench_publish_after_datagram(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut group = c.benchmark_group("gossip_publish_after_datagram");
    for &size in &[1_000usize, 10_000] {
        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, &size| {
            b.iter_custom(|iters| {
                rt.block_on(async {
                    let net = InMemoryNetwork::new();
                    let transport = net.register(addr(1)).await;
                    let _peer = net.register(addr(2)).await;
                    let mut node: MustardNode<InMemoryTransport> =
                        MustardNode::new(NodeId::new("n0"), addr(1), fast_config(), transport);
                    let now = std::time::Instant::now();
                    let labels: std::collections::BTreeMap<String, String> = (0..5)
                        .map(|i| (format!("label-{i}"), format!("value-{i}")))
                        .collect();
                    for i in 0..size {
                        let id = NodeId::new(format!("m{i:05}"));
                        node.membership
                            .add_node(id.clone(), addr(2), 1, labels.clone(), now);
                    }
                    let (members, _members_rx) = tokio::sync::watch::channel(Vec::new());
                    node.set_membership_watch(members);
                    let (roster, _roster_rx) = tokio::sync::watch::channel(Vec::new());
                    node.set_roster_watch(roster);
                    node.publish_membership();

                    let mut elapsed = std::time::Duration::ZERO;
                    for _ in 0..iters {
                        let ping = GossipMessage::new(
                            NodeId::new("m00000"),
                            1,
                            GossipPayload::Ping { updates: vec![] },
                        );
                        let start = Instant::now();
                        node.handle_message(addr(2), ping).await;
                        node.publish_membership();
                        elapsed += start.elapsed();
                    }
                    elapsed
                })
            });
        });
    }
    group.finish();
}

/// A membership watch's receiving end.
type Subscriber = tokio::sync::watch::Receiver<Vec<reliaburger::mustard::MembershipSnapshot>>;

/// A node of `size` members, both membership watches wired as in
/// production, with everything published.
async fn published_node(
    net: &InMemoryNetwork,
    size: usize,
) -> (MustardNode<InMemoryTransport>, [Subscriber; 2]) {
    let transport = net.register(addr(1)).await;
    let mut node: MustardNode<InMemoryTransport> =
        MustardNode::new(NodeId::new("n0"), addr(1), fast_config(), transport);
    let now = std::time::Instant::now();
    let labels: std::collections::BTreeMap<String, String> = (0..5)
        .map(|i| (format!("label-{i}"), format!("value-{i}")))
        .collect();
    for i in 0..size {
        let id = NodeId::new(format!("m{i:05}"));
        node.membership
            .add_node(id, addr(2), 1, labels.clone(), now);
    }
    let (members, members_rx) = tokio::sync::watch::channel(Vec::new());
    node.set_membership_watch(members);
    let (roster, roster_rx) = tokio::sync::watch::channel(Vec::new());
    node.set_roster_watch(roster);
    node.publish_membership();
    (node, [members_rx, roster_rx])
}

/// One join sync's page arriving at a node of `size` members: 64 `Sync`
/// datagrams of 8 new members each, as a joining node pulls them (#2442),
/// published after every datagram (as `run` did) or once for the burst (as
/// `run` paces it now, #1413). Per datagram, the burst costs 64 publishes
/// of an N-member table; paced, one.
fn bench_join_page_publish(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut group = c.benchmark_group("gossip_join_page_publish");
    group.sample_size(10);
    for &size in &[100usize, 1_000, 10_000] {
        for (label, per_datagram) in [("per_datagram", true), ("paced", false)] {
            group.bench_with_input(BenchmarkId::new(label, size), &size, |b, &size| {
                b.iter_custom(|iters| {
                    rt.block_on(async {
                        let mut elapsed = std::time::Duration::ZERO;
                        for iter in 0..iters {
                            let net = InMemoryNetwork::new();
                            let (mut node, _rx) = published_node(&net, size).await;
                            let pages: Vec<GossipMessage> = (0..64u64)
                                .map(|datagram| {
                                    let entries = (0..8u64)
                                        .map(|slot| MembershipUpdate {
                                            node_id: NodeId::new(format!(
                                                "j{iter}-{datagram:02}-{slot}"
                                            )),
                                            address: addr(3),
                                            state: NodeState::Alive,
                                            incarnation: 1,
                                        })
                                        .collect();
                                    let mut message = GossipMessage::new(
                                        NodeId::new("m00000"),
                                        1,
                                        GossipPayload::Sync {
                                            entries,
                                            floors: vec![],
                                            wants_reply: false,
                                            known_members: size as u32,
                                        },
                                    );
                                    message.sequence = datagram + 1;
                                    message
                                })
                                .collect();
                            let start = Instant::now();
                            for page in pages {
                                node.handle_message(addr(2), page).await;
                                if per_datagram {
                                    node.publish_membership();
                                }
                            }
                            node.publish_membership();
                            elapsed += start.elapsed();
                        }
                        elapsed
                    })
                });
            });
        }
    }
    group.finish();
}

/// One council reconciler tick's candidate ranking against N members,
/// with nothing changed since the last tick: ranked afresh (as every tick
/// did) or from the cache (#1413). The fresh ranking sorts the whole
/// membership, O(N log N) a tick; the cached one compares its inputs.
fn bench_council_candidates_per_tick(c: &mut Criterion) {
    use reliaburger::council::CouncilSelectionConfig;
    use reliaburger::council::selection::{CandidateCache, select_council_candidates};
    let mut group = c.benchmark_group("council_candidates_per_tick");
    for &size in &[100usize, 1_000, 10_000] {
        let now = std::time::Instant::now();
        let old = now - std::time::Duration::from_secs(3_600);
        let members: Vec<reliaburger::mustard::MembershipSnapshot> = (0..size)
            .map(|i| reliaburger::mustard::MembershipSnapshot {
                node_id: NodeId::new(format!("m{i:05}")),
                address: addr(2),
                state: NodeState::Alive,
                incarnation: 1,
                is_council: false,
                is_leader: false,
                labels: std::collections::BTreeMap::from([(
                    "zone".to_string(),
                    format!("z{}", i % 3),
                )])
                .into(),
                first_seen: old,
                resources: None,
            })
            .collect();
        let council: Vec<NodeId> = (0..3).map(|i| NodeId::new(format!("m{i:05}"))).collect();
        let config = CouncilSelectionConfig::default();
        group.bench_with_input(BenchmarkId::new("fresh", size), &size, |b, _| {
            b.iter(|| select_council_candidates(&members, &council, 7, &config, now));
        });
        let mut cache = CandidateCache::default();
        group.bench_with_input(BenchmarkId::new("cached", size), &size, |b, _| {
            b.iter(|| cache.select(1, &members, &council, 7, &config, now));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_join_page_publish,
    bench_council_candidates_per_tick,
    bench_publish_after_datagram,
    bench_transport_throughput,
    bench_single_gossip_round,
    bench_convergence,
    bench_dissemination_queue,
);
criterion_main!(benches);
