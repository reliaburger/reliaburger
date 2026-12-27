//! A model of the failover address lease, checked with proptest (#2109).
//!
//! The model runs the real pieces (the holder state machine, the leader's
//! contacts and assigner, the record's `apply`) over a simulated cluster of
//! three to five nodes, with:
//!
//! - renewals and answers delayed up to 1.5 s each, and some lost;
//! - partitions that cut the cluster in two, healing later;
//! - leaders that crash or step down, and elections that take a while;
//! - Buns that crash (the kernel keeps the address until its lifetime runs
//!   out) and restart;
//! - clocks running up to 1% apart;
//! - a kernel whose lifetime check runs up to a second late.
//!
//! The invariant: at no instant do two nodes have the address on their
//! interface. That's what says the three fences are right.

use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::assign::assign;
use super::contacts::AddressContacts;
use super::holder::{Granted, Holder, HolderAction, HolderEvent};
use super::types::{
    AddressChange, AddressName, AddressNetworkOnInterface, AddressPurpose, AddressSpec,
    FailoverAddresses, HolderReport,
};
use crate::meat::NodeId;

/// One simulated step, in milliseconds of real time.
const STEP_MS: u64 = 50;

/// A small deterministic random source, seeded by proptest.
struct Rng(u64);

impl Rng {
    /// Spread the seed with splitmix64 first: xorshift needs a non-zero
    /// state, and `seed | 1` would give seeds 2k and 2k + 1 the same run.
    fn seeded(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Self((z ^ (z >> 31)).max(1))
    }

    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn chance(&mut self, per_million: u64) -> bool {
        self.below(1_000_000) < per_million
    }
}

struct Node {
    id: NodeId,
    /// Clock skew in parts per million.
    skew_ppm: i64,
    /// Whether Bun (and its council seat) is running.
    alive: bool,
    holder: Holder,
    /// When the kernel removes the address, on this node's clock, in ms.
    kernel_expiry_ms: Option<u64>,
    /// When this node next renews, in real ms.
    next_renewal_ms: u64,
    /// The partition side it is on.
    side: u8,
    /// The node this one believes leads. A leader cut off in a minority
    /// still believes it leads until it hears of a newer term.
    believed: Option<usize>,
    /// This node's copy of the council's state: current only while it can
    /// hear the leader.
    replica: FailoverAddresses,
    /// The renewals this node answered while it believed it led.
    contacts: AddressContacts,
}

impl Node {
    fn local_ms(&self, real_ms: u64) -> u64 {
        let real = i128::from(real_ms);
        let local = real + real * i128::from(self.skew_ppm) / 1_000_000;
        u64::try_from(local.max(0)).unwrap_or(0)
    }
}

enum Message {
    Renewal {
        from: usize,
        to: usize,
        sent_local_ms: u64,
    },
    Answer {
        to: usize,
        sent_local_ms: u64,
        held: Option<Granted>,
    },
}

struct Simulation {
    base: Instant,
    rng: Rng,
    nodes: Vec<Node>,
    state: FailoverAddresses,
    leader: Option<usize>,
    term: u64,
    election_at_ms: Option<u64>,
    next_assign_ms: u64,
    in_flight: Vec<(u64, Message)>,
    kernel_lag_ms: u64,
    loss_per_million: u64,
    faults_enabled: bool,
    name: AddressName,
}

impl Simulation {
    fn new(seed: u64, skews: &[i64], kernel_lag_ms: u64, loss_per_million: u64) -> Self {
        let nodes = skews
            .iter()
            .enumerate()
            .map(|(index, skew)| Node {
                id: NodeId(format!("n{index}")),
                skew_ppm: *skew,
                alive: true,
                holder: Holder::new(),
                kernel_expiry_ms: None,
                next_renewal_ms: 100 * index as u64,
                side: 0,
                believed: None,
                replica: FailoverAddresses::default(),
                contacts: AddressContacts::new(),
            })
            .collect();
        let name: AddressName = "front".parse().unwrap();
        let mut state = FailoverAddresses::default();
        state
            .apply(&AddressChange::Declare {
                name: name.clone(),
                spec: AddressSpec {
                    network: "192.168.1.50/24".parse().unwrap(),
                    serves: AddressPurpose::Ingress,
                },
            })
            .unwrap();
        Self {
            base: Instant::now(),
            rng: Rng::seeded(seed),
            nodes,
            state,
            leader: None,
            term: 0,
            election_at_ms: Some(500),
            next_assign_ms: 0,
            in_flight: Vec::new(),
            kernel_lag_ms,
            loss_per_million,
            faults_enabled: true,
            name,
        }
    }

    fn instant(&self, node: usize, real_ms: u64) -> Instant {
        self.base + Duration::from_millis(self.nodes[node].local_ms(real_ms))
    }

    /// Nodes that are alive and on the same side as `node`.
    fn reachable(&self, from: usize, to: usize) -> bool {
        self.nodes[from].alive
            && self.nodes[to].alive
            && self.nodes[from].side == self.nodes[to].side
    }

    /// Whether `leader` can reach a majority now: it can prove it leads and
    /// commit.
    fn has_quorum(&self, leader: usize) -> bool {
        let reached = (0..self.nodes.len())
            .filter(|other| self.reachable(leader, *other))
            .count();
        reached * 2 > self.nodes.len()
    }

    /// Whether `node` passes a leadership proof now.
    fn proves_leadership(&self, node: usize) -> bool {
        self.leader == Some(node) && self.has_quorum(node)
    }

    /// Nodes that can hear the leader learn who it is.
    fn spread_leadership(&mut self) {
        let Some(leader) = self.leader else { return };
        for node in 0..self.nodes.len() {
            if self.reachable(leader, node) {
                self.nodes[node].believed = Some(leader);
                self.nodes[node].replica = self.state.clone();
            }
        }
    }

    fn present(&self, node: usize, real_ms: u64) -> bool {
        self.nodes[node]
            .kernel_expiry_ms
            .is_some_and(|expiry| self.nodes[node].local_ms(real_ms) < expiry + self.kernel_lag_ms)
    }

    fn report(&self) -> HolderReport {
        HolderReport {
            interfaces: vec![AddressNetworkOnInterface {
                address: "192.168.1.11".parse().unwrap(),
                prefix: 24,
            }],
            ..HolderReport::default()
        }
    }

    /// The address as `answering`'s copy of the state lists it for `node`.
    fn held_for(&self, answering: usize, node: usize) -> Option<Granted> {
        self.nodes[answering]
            .replica
            .held_by(&self.nodes[node].id)
            .into_iter()
            .find(|held| held.name == self.name)
            .map(|held| Granted {
                generation: held.generation,
                release_requested: held.release_requested,
            })
    }

    fn send(&mut self, now_ms: u64, message: Message) {
        if self.rng.chance(self.loss_per_million) {
            return;
        }
        let delay = self.rng.below(1_500);
        self.in_flight.push((now_ms + delay, message));
    }

    fn faults(&mut self, now_ms: u64) {
        let count = self.nodes.len();
        // A Bun crashes, about once a minute somewhere.
        if self.rng.chance(1_000_000 * STEP_MS / 60_000) {
            let node = self.rng.below(count as u64) as usize;
            if self.nodes[node].alive {
                self.nodes[node].alive = false;
                if self.leader == Some(node) {
                    self.depose(now_ms);
                }
            }
        }
        // A crashed Bun restarts after a while, sweeping what it finds.
        for node in 0..count {
            if !self.nodes[node].alive && self.rng.chance(1_000_000 * STEP_MS / 10_000) {
                self.nodes[node].alive = true;
                self.nodes[node].holder = Holder::new();
                self.nodes[node].kernel_expiry_ms = None;
            }
        }
        // The network splits, about once every forty seconds, and heals.
        if self.rng.chance(1_000_000 * STEP_MS / 40_000) {
            for node in 0..count {
                self.nodes[node].side = u8::from(self.rng.chance(400_000));
            }
            if let Some(leader) = self.leader
                && !self.has_quorum(leader)
            {
                self.depose(now_ms);
            }
        }
        if self.rng.chance(1_000_000 * STEP_MS / 15_000) {
            for node in &mut self.nodes {
                node.side = 0;
            }
        }
        // A leader steps down now and then.
        if self.leader.is_some() && self.rng.chance(1_000_000 * STEP_MS / 30_000) {
            self.depose(now_ms);
        }
    }

    fn depose(&mut self, now_ms: u64) {
        self.leader = None;
        self.election_at_ms = Some(now_ms + 1_000 + self.rng.below(1_000));
    }

    fn elect(&mut self, now_ms: u64) {
        let Some(at) = self.election_at_ms else {
            return;
        };
        if now_ms < at {
            return;
        }
        let candidates: Vec<usize> = (0..self.nodes.len())
            .filter(|node| self.nodes[*node].alive && self.has_quorum(*node))
            .collect();
        if candidates.is_empty() {
            self.election_at_ms = Some(now_ms + 1_000);
            return;
        }
        let leader = candidates[self.rng.below(candidates.len() as u64) as usize];
        self.leader = Some(leader);
        self.term += 1;
        self.election_at_ms = None;
        // A new leader's contacts start empty, from the moment it took over.
        let now = self.instant(leader, now_ms);
        self.nodes[leader].contacts.observe_term(self.term, now);
        self.next_assign_ms = now_ms;
    }

    fn run_actions(&mut self, node: usize, now_ms: u64, mut actions: Vec<HolderAction>) {
        while !actions.is_empty() {
            let action = actions.remove(0);
            let now = self.instant(node, now_ms);
            match action {
                HolderAction::Probe => {
                    let more = self.nodes[node].holder.on(HolderEvent::ProbeClear, now);
                    actions.extend(more);
                }
                HolderAction::Add { lease_until } | HolderAction::Refresh { lease_until } => {
                    // Worked out when the kernel is told, in whole seconds
                    // rounded down, as `add_until` does; under a second
                    // leaves the earlier lifetime alone.
                    let seconds = lease_until.saturating_duration_since(now).as_secs();
                    if seconds > 0 {
                        self.nodes[node].kernel_expiry_ms =
                            Some(self.nodes[node].local_ms(now_ms) + seconds * 1_000);
                    }
                }
                HolderAction::Remove => {
                    self.nodes[node].kernel_expiry_ms = None;
                    let more = self.nodes[node].holder.on(HolderEvent::Removed, now);
                    actions.extend(more);
                }
                HolderAction::Announce | HolderAction::Drain => {}
                HolderAction::CommitRelease { generation, reason } => {
                    let Some(leader) = self.leader else { continue };
                    if !self.reachable(node, leader) || !self.has_quorum(leader) {
                        continue;
                    }
                    let release = AddressChange::Release {
                        name: self.name.clone(),
                        node: self.nodes[node].id.clone(),
                        generation,
                        reason,
                        at_unix_ms: now_ms,
                    };
                    if self.state.apply(&release).is_ok() {
                        let more = self.nodes[node]
                            .holder
                            .on(HolderEvent::ReleaseCommitted, now);
                        actions.extend(more);
                    }
                }
            }
        }
    }

    fn step(&mut self, now_ms: u64) {
        if self.faults_enabled {
            self.faults(now_ms);
        }
        self.elect(now_ms);
        self.spread_leadership();

        // Renewals leave.
        for node in 0..self.nodes.len() {
            if !self.nodes[node].alive || now_ms < self.nodes[node].next_renewal_ms {
                continue;
            }
            self.nodes[node].next_renewal_ms = now_ms + 1_000;
            let Some(to) = self.nodes[node].believed else {
                continue;
            };
            let sent_local_ms = self.nodes[node].local_ms(now_ms);
            self.send(
                now_ms,
                Message::Renewal {
                    from: node,
                    to,
                    sent_local_ms,
                },
            );
        }

        // Messages arrive.
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.in_flight)
            .into_iter()
            .partition(|(at, _)| *at <= now_ms);
        self.in_flight = later;
        for (_, message) in due {
            match message {
                Message::Renewal {
                    from,
                    to,
                    sent_local_ms,
                } => {
                    // Answered only by a node that proves it leads now: a
                    // quorum answers its heartbeat. One that merely
                    // believes it leads, cut off in a minority, can't.
                    if !self.reachable(from, to) || !self.proves_leadership(to) {
                        continue;
                    }
                    let answered = self.instant(to, now_ms);
                    let report = self.report();
                    let id = self.nodes[from].id.clone();
                    self.nodes[to].contacts.record(id, report, answered);
                    let held = self.held_for(to, from);
                    self.send(
                        now_ms,
                        Message::Answer {
                            to: from,
                            sent_local_ms,
                            held,
                        },
                    );
                }
                Message::Answer {
                    to,
                    sent_local_ms,
                    held,
                } => {
                    if !self.nodes[to].alive {
                        continue;
                    }
                    let sent_at = self.base + Duration::from_millis(sent_local_ms);
                    let now = self.instant(to, now_ms);
                    let actions = self.nodes[to]
                        .holder
                        .on(HolderEvent::Answered { held, sent_at }, now);
                    self.run_actions(to, now_ms, actions);
                }
            }
        }

        // Every node checks its lease.
        for node in 0..self.nodes.len() {
            if !self.nodes[node].alive {
                continue;
            }
            let now = self.instant(node, now_ms);
            let actions = self.nodes[node].holder.on(HolderEvent::Tick, now);
            self.run_actions(node, now_ms, actions);
        }

        // The leader assigns once a second.
        if let Some(leader) = self.leader
            && now_ms >= self.next_assign_ms
            && self.has_quorum(leader)
        {
            self.next_assign_ms = now_ms + 1_000;
            let now = self.instant(leader, now_ms);
            let changes = assign(
                &self.state,
                &self.nodes[leader].contacts,
                &self.nodes[leader].id,
                now,
                now_ms,
            );
            for change in changes {
                let _ = self.state.apply(&change);
            }
        }
    }

    /// Run for `duration_ms`; return the first instant two nodes had the
    /// address, and how many real ms some node held it.
    fn run(&mut self, duration_ms: u64) -> (Option<String>, u64) {
        let mut held_ms = 0;
        let mut now_ms = 0;
        while now_ms < duration_ms {
            self.step(now_ms);
            let holding: Vec<usize> = (0..self.nodes.len())
                .filter(|node| self.present(*node, now_ms))
                .collect();
            if holding.len() > 1 {
                return (
                    Some(format!(
                        "at {now_ms} ms nodes {holding:?} all have the address; record {:?}",
                        self.state.records.get(&self.name)
                    )),
                    held_ms,
                );
            }
            if !holding.is_empty() {
                held_ms += STEP_MS;
            }
            now_ms += STEP_MS;
        }
        (None, held_ms)
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn no_two_nodes_ever_hold_the_address_at_once(
        seed in any::<u64>(),
        skews in proptest::collection::vec(-10_000i64..=10_000, 3..=5),
        kernel_lag_ms in 0u64..=1_000,
        loss_per_million in 0u64..=200_000,
    ) {
        let mut simulation = Simulation::new(seed, &skews, kernel_lag_ms, loss_per_million);
        let (overlap, _) = simulation.run(180_000);
        prop_assert!(overlap.is_none(), "{}", overlap.unwrap_or_default());
    }
}

/// Every seed proptest hands over is its own case: seeds 2k and 2k + 1 must
/// not draw the same faults (#3250).
#[test]
fn adjacent_seeds_draw_different_faults() {
    for even in [0u64, 2, 6, 1 << 40] {
        let mut first = Simulation::new(even, &[0, 0, 0], 0, 0);
        let mut second = Simulation::new(even + 1, &[0, 0, 0], 0, 0);
        let draws = |simulation: &mut Simulation| -> Vec<u64> {
            (0..8).map(|_| simulation.rng.next()).collect()
        };
        assert_ne!(
            draws(&mut first),
            draws(&mut second),
            "seeds {even} and {} draw the same faults",
            even + 1
        );
    }
}

/// With nothing going wrong, the address is held nearly all the time: the
/// model isn't safe merely because nobody ever holds anything.
#[test]
fn a_quiet_cluster_holds_the_address_almost_all_the_time() {
    let mut simulation = Simulation::new(7, &[0, 0, 0], 0, 0);
    simulation.faults_enabled = false;
    let (overlap, held_ms) = simulation.run(60_000);
    assert!(overlap.is_none(), "{overlap:?}");
    // The first election and grant take a couple of seconds.
    assert!(held_ms > 55_000, "held for only {held_ms} ms of 60 s");
}

/// The leader and the holder are cut off together in a minority. The old
/// leader can't prove it leads, so it stops answering the holder, which
/// drops the address before the majority's new leader grants it again.
#[test]
fn a_leader_cut_off_with_the_holder_stops_keeping_it_alive() {
    let mut simulation = Simulation::new(11, &[0, 0, 0, 0, 0], 1_000, 0);
    simulation.faults_enabled = false;
    let (overlap, _) = simulation.run(10_000);
    assert!(overlap.is_none(), "{overlap:?}");
    let leader = simulation.leader.expect("a leader after 10 s");
    let holder = (0..5)
        .find(|node| simulation.present(*node, 10_000))
        .expect("a holder after 10 s");
    assert_ne!(leader, holder, "the leader prefers another node");
    simulation.nodes[leader].side = 1;
    simulation.nodes[holder].side = 1;
    simulation.depose(10_000);
    let mut now_ms = 10_000;
    let mut majority_took_it = false;
    while now_ms < 40_000 {
        simulation.step(now_ms);
        let holding: Vec<usize> = (0..5)
            .filter(|node| simulation.present(*node, now_ms))
            .collect();
        assert!(holding.len() <= 1, "at {now_ms} ms: {holding:?}");
        if holding.iter().any(|node| simulation.nodes[*node].side == 0) {
            majority_took_it = true;
        }
        now_ms += STEP_MS;
    }
    assert!(majority_took_it, "the majority never took the address over");
}
