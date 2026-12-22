//! Spike S12 as a property test (#657): a model of cold moves, checked with
//! proptest.
//!
//! The model runs the real pieces (the record's `apply`, the leader's
//! [`plan::next`], the node's [`node::decide`] and its [`MoveFence`]) over a
//! simulated cluster of three nodes and one replica, with:
//!
//! - operators asking for moves to any node, and cancelling them;
//! - new specs of the app, which cancel a move before activation;
//! - leaders that crash or step down, forgetting every report and every
//!   deadline clock they held, and elections that take a while;
//! - partitions that cut a node off from the council, healing later;
//! - assignments and reports delayed and lost, reports duplicated and
//!   reordered; a node's own assignments arrive in the order the leader sent
//!   them, as its polls answer one at a time, and none survives its Bun;
//! - Buns that crash and restart, while the replica's container keeps
//!   running (a Bun crash doesn't stop its workloads);
//! - stops that take several ticks, during which the runtime lists the
//!   replica as `stopping` and reports read that inventory, as a real node's
//!   do (#657 review, H1);
//! - starts that fail, some after the replica has already begun to run;
//! - nodes that die outright, their containers with them, and come back
//!   later or never; the leader's ordinary scheduling re-places a replica
//!   from a dead node when no move holds it (#657 review, H2);
//! - the clock jumping past the move deadlines.
//!
//! The invariants, checked after every event:
//!
//! 1. At no instant do two nodes run the replica.
//! 2. No stale replay: a node starts the replica at epoch `e` only if it
//!    owned the replica at every epoch the council has handed out since.
//! 3. Activation commits only once the source has its fence on disk at the
//!    move's epoch and no longer runs the replica.
//!
//! One assumption the model makes and doesn't test: a node gossip declares
//! dead isn't still running. A dead node here dies with its containers, and
//! a node merely cut off stays up in the leader's view. Ordinary failover,
//! with or without moves, rests on the same assumption: a released replica
//! is re-placed at the epoch it has, and a node that never gave it up has no
//! fence to stop it. So "at most one node runs it" holds as long as gossip
//! only declares dead a node that is (#657 review, R2-1). A volume app
//! doesn't fail over at all while its home node is merely out of the cluster:
//! it waits for that node.
//!
//! Then the faults stop, and every move must end, and the replica must end
//! running on exactly one live node, the one the council places it on: a
//! move never leaves it pinned to a node that can't run it.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::fence::MoveFence;
use super::node::{self, MoveOrder, MoveReport, NodeAction, NodeMoves, ReplicaGrant, Running};
use super::plan;
use super::types::{Admission, Applied, MoveChange, MoveMode, MovePhase, Moves, Replica};
use crate::meat::NodeId;
use crate::meat::types::AppId;

const NODES: usize = 3;
const STEP_MS: u64 = 1_000;

/// A small deterministic random source, seeded by proptest.
struct Rng(u64);

impl Rng {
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

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// What the council has committed.
struct Council {
    moves: Moves,
    /// The node the replica is placed on.
    placed_on: usize,
    /// The spec's fingerprint.
    spec: u64,
    /// Who owned the replica at each epoch.
    owners: Vec<usize>,
}

/// The replica's container on one node.
#[derive(Clone)]
struct Container {
    epoch: u64,
    state: &'static str,
    /// Ticks left until a stop finishes, once one began.
    stopping_for: Option<u64>,
}

/// One node: its Bun, its durable fence and the container it may run.
struct Node {
    bun_alive: bool,
    /// The whole machine is down: its containers died with it.
    dead: bool,
    /// Cut off from the council and the leader.
    cut_off: bool,
    fence: MoveFence,
    /// The replica's container, which outlives a Bun crash.
    container: Option<Container>,
    /// The assignment Bun acts on, lost when Bun crashes.
    assignment: Option<Assignment>,
}

#[derive(Clone)]
struct Assignment {
    grants: Vec<ReplicaGrant>,
    moves: NodeMoves,
}

enum Message {
    Assignment { to: usize, assignment: Assignment },
    Report(MoveReport),
}

struct InFlight {
    deliver_at: u64,
    message: Message,
}

/// The leader: where it runs, the reports it has heard, and when it first
/// saw each move in its phase (its own deadline clocks).
struct Leader {
    node: usize,
    reports: BTreeSet<MoveReport>,
    watched: BTreeMap<(u64, MovePhase), u64>,
}

struct Simulation {
    rng: Rng,
    council: Council,
    nodes: Vec<Node>,
    leader: Option<Leader>,
    in_flight: Vec<InFlight>,
    step: u64,
    now_ms: u64,
    faults: bool,
}

fn replica() -> Replica {
    Replica {
        app: AppId::new("db", "default"),
        ordinal: 0,
    }
}

fn node_id(index: usize) -> NodeId {
    NodeId(format!("n{index}"))
}

fn index_of(node: &NodeId) -> usize {
    node.0[1..].parse().unwrap()
}

impl Simulation {
    fn new(seed: u64) -> Self {
        let mut nodes: Vec<Node> = (0..NODES)
            .map(|_| Node {
                bun_alive: true,
                dead: false,
                cut_off: false,
                fence: MoveFence::default(),
                container: None,
                assignment: None,
            })
            .collect();
        nodes[0].container = Some(Container {
            epoch: 0,
            state: "ready",
            stopping_for: None,
        });
        Self {
            rng: Rng(seed | 1),
            council: Council {
                moves: Moves::default(),
                placed_on: 0,
                spec: 1,
                owners: vec![0],
            },
            nodes,
            leader: Some(Leader {
                node: 0,
                reports: BTreeSet::new(),
                watched: BTreeMap::new(),
            }),
            in_flight: Vec::new(),
            step: 0,
            now_ms: 1_000_000,
            faults: true,
        }
    }

    /// What the council admits a move against. A target gossip doesn't see
    /// alive is refused by the API before the council sees the request; the
    /// model folds that in as a retired target.
    fn admission(&self, target: usize) -> Admission {
        Admission {
            placed_on: Some(node_id(self.council.placed_on)),
            spec_fingerprint: Some(self.council.spec.to_string()),
            managed_volumes: false,
            volume_sharers: false,
            volumes: Vec::new(),
            sized_volumes: false,
            host_paths: false,
            daemon_set: false,
            target_retired: self.nodes[target].dead,
            target_cordoned: false,
            rollout_in_flight: false,
            max_unavailable: 1,
            others_unavailable: 0,
            step_held: false,
        }
    }

    /// Commit a change, as the council would.
    fn commit(&mut self, change: &MoveChange, target: usize) -> Result<(), String> {
        let admission = self.admission(target);
        let before = self.council.moves.clone();
        let applied = self
            .council
            .moves
            .apply(change, &admission)
            .map_err(|refusal| refusal.to_string())?;
        if let Applied::Activated { target, .. } = &applied {
            let record = before
                .live()
                .find(|record| record.phase == MovePhase::StateReady)
                .expect("activation follows state-ready");
            let source = &self.nodes[index_of(&record.source)];
            // Invariant 3.
            assert!(
                !source.fence.allows(&record.replica, record.epoch),
                "step {}: activation of {} committed before the source fenced epoch {}",
                self.step,
                record.id,
                record.epoch
            );
            assert!(
                source.container.is_none(),
                "step {}: activation of {} committed while the source still runs",
                self.step,
                record.id
            );
            self.council.placed_on = index_of(target);
        }
        if applied != Applied::Unchanged {
            let epoch = self.council.moves.epoch(&replica()) as usize;
            while self.council.owners.len() <= epoch {
                self.council.owners.push(self.council.placed_on);
            }
        }
        Ok(())
    }

    fn assignment_for(&self, index: usize) -> Assignment {
        let me = node_id(index);
        let grants = if self.council.placed_on == index {
            vec![ReplicaGrant {
                replica: replica(),
                epoch: self.council.moves.epoch(&replica()),
            }]
        } else {
            vec![]
        };
        let mut moves = NodeMoves::default();
        for record in self.council.moves.live() {
            let order = MoveOrder {
                id: record.id,
                replica: record.replica.clone(),
                epoch: record.epoch,
                phase: record.phase,
                volumes: Vec::new(),
                peer: None,
                sized: false,
            };
            if record.source == me {
                moves.outgoing.push(order.clone());
            }
            if record.target == me {
                moves.incoming.push(order);
            }
        }
        Assignment { grants, moves }
    }

    fn send(&mut self, message: Message) {
        if self.faults && self.rng.chance(10) {
            return; // lost
        }
        let mut deliver_at = self.step + if self.faults { self.rng.below(8) } else { 0 };
        match &message {
            // A node polls one request at a time: its answers arrive in
            // the order the leader sent them, never duplicated.
            Message::Assignment { to, .. } => {
                let latest = self
                    .in_flight
                    .iter()
                    .filter_map(|flight| match &flight.message {
                        Message::Assignment { to: other, .. } if other == to => {
                            Some(flight.deliver_at)
                        }
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0);
                deliver_at = deliver_at.max(latest);
            }
            Message::Report(report) => {
                if self.faults && self.rng.chance(10) {
                    let copy = InFlight {
                        deliver_at: deliver_at + self.rng.below(12),
                        message: Message::Report(report.clone()),
                    };
                    self.in_flight.push(copy);
                }
            }
        }
        self.in_flight.push(InFlight {
            deliver_at,
            message,
        });
    }

    fn leader_reachable(&self) -> bool {
        self.leader
            .as_ref()
            .is_some_and(|leader| !self.nodes[leader.node].cut_off && !self.nodes[leader.node].dead)
    }

    fn health(&self, index: usize) -> plan::NodeHealth {
        if self.nodes[index].dead {
            plan::NodeHealth::Down
        } else {
            plan::NodeHealth::Up
        }
    }

    fn leader_tick(&mut self) {
        if !self.leader_reachable() {
            return;
        }
        let spec = self.council.spec.to_string();
        let placed = node_id(self.council.placed_on);
        let now = self.now_ms;
        let held: Vec<_> = self
            .council
            .moves
            .records
            .values()
            .filter(|record| {
                self.council.moves.holds(&record.replica)
                    && self
                        .council
                        .moves
                        .latest_for(&record.replica)
                        .is_some_and(|latest| latest.id == record.id)
            })
            .cloned()
            .collect();
        let health: Vec<plan::NodeHealth> = (0..NODES).map(|index| self.health(index)).collect();
        let Some(leader) = self.leader.as_mut() else {
            return;
        };
        let mut changes = Vec::new();
        for record in &held {
            let started = *leader
                .watched
                .entry((record.id.0, record.phase))
                .or_insert(now);
            if let Some(change) = plan::next(
                record,
                plan::Context {
                    reports: &leader.reports,
                    spec_fingerprint: Some(&spec),
                    placed_on: Some(&placed),
                    source: health[index_of(&record.source)],
                    target: health[index_of(&record.target)],
                    waited_ms: now - started,
                    now_unix_ms: now,
                    import: None,
                    hashing: None,
                },
            ) {
                changes.push((change, index_of(&record.target)));
            }
        }
        for (change, target) in changes {
            // A refusal is a stale plan, as in the real leader: plan again.
            let _ = self.commit(&change, target);
        }
        // Ordinary scheduling: a replica on a dead node that no move holds
        // goes to a live one, at the epoch it has.
        if self.nodes[self.council.placed_on].dead && !self.council.moves.holds(&replica()) {
            let live: Vec<usize> = (0..NODES).filter(|i| !self.nodes[*i].dead).collect();
            if !live.is_empty() {
                let pick = live[self.rng.below(live.len() as u64) as usize];
                self.council.placed_on = pick;
                let epoch = self.council.moves.epoch(&replica()) as usize;
                self.council.owners.truncate(epoch);
                self.council.owners.push(pick);
            }
        }
        for index in 0..NODES {
            if self.nodes[index].cut_off || self.nodes[index].dead {
                continue;
            }
            let assignment = self.assignment_for(index);
            self.send(Message::Assignment {
                to: index,
                assignment,
            });
        }
    }

    fn node_tick(&mut self, index: usize) {
        let node = &self.nodes[index];
        if !node.bun_alive || node.dead {
            return;
        }
        let Some(assignment) = node.assignment.clone() else {
            return;
        };
        let running: Vec<Running> = node
            .container
            .iter()
            .map(|container| Running {
                replica: replica(),
                epoch: container.epoch,
                state: container.state,
            })
            .collect();
        let actions = node::decide(
            &node_id(index),
            &assignment.grants,
            &assignment.moves,
            &node.fence,
            &running,
            |_| true,
        );
        for action in actions {
            match action {
                NodeAction::Fence { replica, epoch } => {
                    if self.faults && self.rng.chance(3) {
                        // Bun crashes before the fence is on disk.
                        self.crash_bun(index);
                        return;
                    }
                    self.nodes[index].fence.retire(&replica, epoch);
                    if self.faults && self.rng.chance(3) {
                        // ... or just after.
                        self.crash_bun(index);
                        return;
                    }
                }
                NodeAction::Stop(_) => {
                    // A stop takes a while: the runtime lists the replica as
                    // stopping until it's gone.
                    let ticks = if self.faults {
                        1 + self.rng.below(5)
                    } else {
                        1
                    };
                    if let Some(container) = self.nodes[index].container.as_mut() {
                        container.state = "stopping";
                        container.stopping_for = Some(ticks);
                    }
                }
                NodeAction::Adopt { epoch, .. } => {
                    if let Some(container) = self.nodes[index].container.as_mut() {
                        container.epoch = epoch;
                    }
                }
                NodeAction::Start { epoch, .. } => {
                    self.check_start(index, epoch);
                    // A start can fail before the process runs, or after.
                    let runs = !(self.faults && self.rng.chance(15));
                    if runs {
                        self.nodes[index].container = Some(Container {
                            epoch,
                            state: "starting",
                            stopping_for: None,
                        });
                    }
                    self.check_one_runs();
                }
                NodeAction::Report(report) => {
                    if !self.nodes[index].cut_off {
                        self.send(Message::Report(report));
                    }
                }
            }
        }
    }

    /// The runtime's own progress: stops finish, starts turn ready.
    fn runtime_tick(&mut self) {
        for node in &mut self.nodes {
            let Some(container) = node.container.as_mut() else {
                continue;
            };
            match container.stopping_for {
                Some(0) | Some(1) => node.container = None,
                Some(left) => container.stopping_for = Some(left - 1),
                None if container.state == "starting" => container.state = "ready",
                None => {}
            }
        }
    }

    fn crash_bun(&mut self, index: usize) {
        let node = &mut self.nodes[index];
        node.bun_alive = false;
        node.assignment = None;
        // Its polls die with it.
        self.in_flight.retain(
            |flight| !matches!(&flight.message, Message::Assignment { to, .. } if *to == index),
        );
    }

    fn kill_node(&mut self, index: usize) {
        self.crash_bun(index);
        let node = &mut self.nodes[index];
        node.dead = true;
        node.container = None;
        if self
            .leader
            .as_ref()
            .is_some_and(|leader| leader.node == index)
        {
            self.leader = None;
        }
    }

    /// Invariant 2: a start at `epoch` only by the node that owned the
    /// replica at every epoch since.
    fn check_start(&self, index: usize, epoch: u64) {
        let owners = &self.council.owners;
        let later = owners.get(epoch as usize..).unwrap_or(&[]);
        assert!(
            !later.is_empty() && later.iter().all(|owner| *owner == index),
            "step {}: n{index} started the replica at epoch {epoch}, but the owners since are {:?}",
            self.step,
            later
        );
    }

    /// Invariant 1.
    fn check_one_runs(&self) {
        let runners: Vec<usize> = (0..NODES)
            .filter(|index| self.nodes[*index].container.is_some())
            .collect();
        assert!(
            runners.len() <= 1,
            "step {}: the replica runs on {runners:?}",
            self.step
        );
    }

    fn deliver(&mut self) {
        let step = self.step;
        let mut due = Vec::new();
        let mut index = 0;
        while index < self.in_flight.len() {
            if self.in_flight[index].deliver_at <= step {
                due.push(self.in_flight.remove(index));
            } else {
                index += 1;
            }
        }
        for message in due {
            match message.message {
                Message::Assignment { to, assignment } => {
                    let node = &mut self.nodes[to];
                    if node.bun_alive && !node.cut_off && !node.dead {
                        node.assignment = Some(assignment);
                    }
                }
                Message::Report(report) => {
                    if self.leader_reachable()
                        && let Some(leader) = self.leader.as_mut()
                    {
                        leader.reports.insert(report);
                    }
                }
            }
        }
    }

    fn fault(&mut self) {
        match self.rng.below(100) {
            0..=7 => {
                let target = self.rng.below(NODES as u64) as usize;
                if self.leader_reachable() {
                    let _ = self.commit(
                        &MoveChange::Request {
                            replica: replica(),
                            source: node_id(self.council.placed_on),
                            target: node_id(target),
                            mode: MoveMode::Cold,
                            requested_by: "operator".into(),
                            cause: crate::moves::MoveCause::Operator,
                            transport: crate::moves::VolumeTransport::NodeCertificates,
                            at_unix_ms: self.now_ms,
                        },
                        target,
                    );
                }
            }
            8..=10 => {
                if self.leader_reachable()
                    && let Some(record) = self.council.moves.records.values().next_back().cloned()
                {
                    let _ = self.commit(
                        &MoveChange::Cancel {
                            id: record.id,
                            reason: "operator".into(),
                            at_unix_ms: self.now_ms,
                        },
                        index_of(&record.target),
                    );
                }
            }
            11 => {
                if self.leader_reachable() {
                    self.council.spec += 1;
                }
            }
            12..=15 => self.leader = None,
            16..=19 => {
                let index = self.rng.below(NODES as u64) as usize;
                self.nodes[index].cut_off = true;
            }
            20..=27 => {
                let index = self.rng.below(NODES as u64) as usize;
                self.nodes[index].cut_off = false;
            }
            28..=31 => {
                let index = self.rng.below(NODES as u64) as usize;
                self.crash_bun(index);
            }
            32..=40 => {
                let index = self.rng.below(NODES as u64) as usize;
                self.nodes[index].bun_alive = true;
            }
            41 => self.now_ms += plan::HEALTHY_DEADLINE_MS + 1,
            42 => {
                let index = self.rng.below(NODES as u64) as usize;
                self.kill_node(index);
            }
            43..=44 => {
                let index = self.rng.below(NODES as u64) as usize;
                if self.nodes[index].dead {
                    self.nodes[index].dead = false;
                    self.nodes[index].bun_alive = true;
                }
            }
            _ => {}
        }
    }

    fn elect(&mut self) {
        if self.leader.is_none() && (!self.faults || self.rng.chance(30)) {
            let candidates: Vec<usize> = (0..NODES)
                .filter(|index| !self.nodes[*index].cut_off && !self.nodes[*index].dead)
                .collect();
            if let Some(index) = candidates.get(self.rng.below(candidates.len() as u64) as usize) {
                self.leader = Some(Leader {
                    node: *index,
                    reports: BTreeSet::new(),
                    watched: BTreeMap::new(),
                });
            }
        }
    }

    fn tick(&mut self) {
        self.step += 1;
        self.now_ms += STEP_MS;
        if self.faults {
            self.fault();
        }
        self.elect();
        self.deliver();
        self.leader_tick();
        for index in 0..NODES {
            self.node_tick(index);
        }
        self.runtime_tick();
        self.check_one_runs();
    }

    /// The faults stop. Partitions heal and Buns restart; a node that died
    /// may stay dead, which is the case a move must not pin the replica to.
    fn heal(&mut self) {
        self.faults = false;
        for node in &mut self.nodes {
            node.cut_off = false;
            if !node.dead {
                node.bun_alive = true;
            }
        }
        if self.nodes.iter().all(|node| node.dead) {
            self.nodes[0].dead = false;
            self.nodes[0].bun_alive = true;
        }
    }

    /// Every move has ended, and the replica runs on exactly one live node:
    /// the one the council places it on.
    fn settled(&self) -> Result<(), String> {
        if let Some(live) = self.council.moves.live().next() {
            return Err(format!("{} is still {}", live.id, live.phase));
        }
        let runners: Vec<usize> = (0..NODES)
            .filter(|index| self.nodes[*index].container.is_some())
            .collect();
        if runners != vec![self.council.placed_on] {
            return Err(format!(
                "placed on n{} (dead: {}) but running on {runners:?}; moves: {:?}",
                self.council.placed_on,
                self.nodes[self.council.placed_on].dead,
                self.council
                    .moves
                    .records
                    .values()
                    .map(|record| (record.id, record.phase))
                    .collect::<Vec<_>>()
            ));
        }
        Ok(())
    }
}

fn run(seed: u64, fault_steps: u64) -> Result<Vec<MovePhase>, String> {
    let mut simulation = Simulation::new(seed);
    for _ in 0..fault_steps {
        simulation.tick();
    }
    simulation.heal();
    // Long enough for every deadline to pass.
    for _ in 0..(plan::HEALTHY_DEADLINE_MS / STEP_MS + 120) {
        simulation.tick();
    }
    simulation.settled()?;
    Ok(simulation
        .council
        .moves
        .records
        .values()
        .map(|record| record.phase)
        .collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn at_most_one_node_runs_the_replica_and_nothing_stale_replays(
        seed in any::<u64>(),
        fault_steps in 50u64..=600,
    ) {
        let outcome = run(seed, fault_steps);
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }
}

fn start_move(simulation: &mut Simulation, target: usize) {
    let at = simulation.now_ms;
    simulation
        .commit(
            &MoveChange::Request {
                replica: replica(),
                source: node_id(0),
                target: node_id(target),
                mode: MoveMode::Cold,
                requested_by: "operator".into(),
                cause: crate::moves::MoveCause::Operator,
                transport: crate::moves::VolumeTransport::NodeCertificates,
                at_unix_ms: at,
            },
            target,
        )
        .unwrap();
}

/// The model isn't safe merely because nothing ever moves: with no faults, a
/// move completes.
#[test]
fn a_quiet_cluster_completes_a_move() {
    let mut simulation = Simulation::new(7);
    simulation.heal();
    start_move(&mut simulation, 2);
    for _ in 0..40 {
        simulation.tick();
    }
    simulation.settled().unwrap();
    assert_eq!(simulation.council.placed_on, 2);
    let record = simulation.council.moves.records.values().next().unwrap();
    assert_eq!(record.phase, MovePhase::Completed);
    assert_eq!(
        simulation.nodes[2]
            .container
            .as_ref()
            .map(|container| container.epoch),
        Some(1)
    );
}

/// A target that dies right after activation doesn't pin the replica: the
/// leader releases the move, and ordinary scheduling puts it on a live node.
#[test]
fn a_target_that_dies_after_activation_doesnt_pin_the_replica() {
    let mut simulation = Simulation::new(11);
    simulation.heal();
    start_move(&mut simulation, 2);
    for _ in 0..40 {
        simulation.tick();
        if simulation.council.placed_on == 2 {
            break;
        }
    }
    assert_eq!(simulation.council.placed_on, 2, "activated");
    simulation.kill_node(2);
    for _ in 0..60 {
        simulation.tick();
    }
    simulation.settled().unwrap();
    let record = simulation.council.moves.records.values().next().unwrap();
    assert_eq!(record.phase, MovePhase::Released);
    assert_ne!(simulation.council.placed_on, 2);
}

/// Across many seeds, the faults still let moves complete, cancel and
/// release: the property test explores every outcome.
#[test]
fn the_model_reaches_every_outcome() {
    let mut seen = BTreeSet::new();
    for seed in 0..200 {
        if let Ok(phases) = run(seed, 300) {
            seen.extend(phases);
        }
    }
    for outcome in [
        MovePhase::Completed,
        MovePhase::Cancelled,
        MovePhase::Released,
    ] {
        assert!(seen.contains(&outcome), "no run ended {outcome}: {seen:?}");
    }
}
