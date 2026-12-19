//! Spike S12 as a property test (#657): a model of cold moves, checked with
//! proptest.
//!
//! The model runs the real pieces (the record's `apply`, the leader's
//! [`plan::next`], the node's [`node::decide`] and its [`MoveFence`]) over a
//! simulated cluster of three nodes and one replica, with:
//!
//! - operators asking for moves to any node, and cancelling them;
//! - new specs of the app, which cancel a move before activation;
//! - leaders that crash or step down, forgetting every report they held,
//!   and elections that take a while;
//! - partitions that cut a node off from the council, healing later;
//! - assignments and reports delayed, duplicated, reordered and lost;
//! - Buns that crash and restart, while the replica's container keeps
//!   running (a Bun crash doesn't stop its workloads);
//! - starts that fail, some after the replica has already begun to run;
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
//! Then the faults stop, and every move must end: completed, cancelled or
//! recovery-required (which the contract allows). After a completed or
//! cancelled move exactly one node runs the replica, the one the council
//! placed it on.

use std::collections::BTreeSet;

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
    /// Bumped with every committed entry, so a node can tell an older
    /// assignment from a newer one.
    revision: u64,
    /// Who owned the replica at each epoch.
    owners: Vec<usize>,
}

/// One node: its Bun, its durable fence and the container it may run.
struct Node {
    bun_alive: bool,
    /// Cut off from the council and the leader.
    cut_off: bool,
    fence: MoveFence,
    /// The replica's container, which outlives a Bun crash.
    running: Option<Running>,
    /// The newest assignment Bun has seen, lost when Bun crashes.
    assignment: Option<Assignment>,
}

#[derive(Clone)]
struct Assignment {
    revision: u64,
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

struct Simulation {
    rng: Rng,
    council: Council,
    nodes: Vec<Node>,
    /// The node the leader runs on, and the reports it has heard.
    leader: Option<(usize, BTreeSet<MoveReport>)>,
    in_flight: Vec<InFlight>,
    step: u64,
    now_unix_ms: u64,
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
                cut_off: false,
                fence: MoveFence::default(),
                running: None,
                assignment: None,
            })
            .collect();
        nodes[0].running = Some(Running {
            replica: replica(),
            epoch: 0,
            healthy: true,
        });
        Self {
            rng: Rng(seed | 1),
            council: Council {
                moves: Moves::default(),
                placed_on: 0,
                spec: 1,
                revision: 1,
                owners: vec![0],
            },
            nodes,
            leader: Some((0, BTreeSet::new())),
            in_flight: Vec::new(),
            step: 0,
            now_unix_ms: 1_000_000,
            faults: true,
        }
    }

    fn admission(&self) -> Admission {
        Admission {
            placed_on: Some(node_id(self.council.placed_on)),
            spec_fingerprint: Some(self.council.spec.to_string()),
            managed_volumes: false,
            host_paths: false,
            daemon_set: false,
            target_retired: false,
            target_cordoned: false,
            rollout_in_flight: false,
            max_unavailable: 1,
        }
    }

    /// Commit a change, as the council would: the leader must be able to
    /// reach a majority, which a cut-off leader can't.
    fn commit(&mut self, change: &MoveChange) -> Result<(), String> {
        let admission = self.admission();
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
                source.running.is_none(),
                "step {}: activation of {} committed while the source still runs",
                self.step,
                record.id
            );
            self.council.placed_on = index_of(target);
        }
        if applied != Applied::Unchanged {
            self.council.revision += 1;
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
            };
            if record.source == me {
                moves.outgoing.push(order.clone());
            }
            if record.target == me {
                moves.incoming.push(order);
            }
        }
        Assignment {
            revision: self.council.revision,
            grants,
            moves,
        }
    }

    fn send(&mut self, message: Message) {
        if self.faults && self.rng.chance(10) {
            return; // lost
        }
        let delay = if self.faults { self.rng.below(8) } else { 0 };
        let duplicate = self.faults && self.rng.chance(10);
        let deliver_at = self.step + delay;
        if duplicate {
            let copy = match &message {
                Message::Assignment { to, assignment } => Message::Assignment {
                    to: *to,
                    assignment: assignment.clone(),
                },
                Message::Report(report) => Message::Report(report.clone()),
            };
            self.in_flight.push(InFlight {
                deliver_at: deliver_at + self.rng.below(12),
                message: copy,
            });
        }
        self.in_flight.push(InFlight {
            deliver_at,
            message,
        });
    }

    fn leader_reachable(&self) -> Option<usize> {
        self.leader
            .as_ref()
            .map(|(index, _)| *index)
            .filter(|index| !self.nodes[*index].cut_off)
    }

    fn leader_tick(&mut self) {
        let Some(leader) = self.leader_reachable() else {
            return;
        };
        let reports = self
            .leader
            .as_ref()
            .map(|(_, r)| r.clone())
            .unwrap_or_default();
        let spec = self.council.spec.to_string();
        let placed = node_id(self.council.placed_on);
        let changes: Vec<MoveChange> = self
            .council
            .moves
            .live()
            .filter_map(|record| {
                plan::next(
                    record,
                    plan::Context {
                        reports: &reports,
                        spec_fingerprint: Some(&spec),
                        placed_on: Some(&placed),
                        now_unix_ms: self.now_unix_ms,
                    },
                )
            })
            .collect();
        for change in changes {
            // A refusal is a stale plan, as in the real leader: plan again.
            let _ = self.commit(&change);
        }
        let _ = leader;
        for index in 0..NODES {
            if self.nodes[index].cut_off {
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
        if !node.bun_alive {
            return;
        }
        let Some(assignment) = node.assignment.clone() else {
            return;
        };
        let running: Vec<Running> = node.running.iter().cloned().collect();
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
                    self.nodes[index].running = None;
                }
                NodeAction::Adopt { replica, epoch } => {
                    if let Some(run) = self.nodes[index].running.as_mut() {
                        assert_eq!(run.replica, replica);
                        run.epoch = epoch;
                    }
                }
                NodeAction::Start { replica, epoch } => {
                    self.check_start(index, epoch);
                    // A start can fail before the process runs, or after.
                    let runs = !(self.faults && self.rng.chance(15));
                    if runs {
                        self.nodes[index].running = Some(Running {
                            replica,
                            epoch,
                            healthy: true,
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

    fn crash_bun(&mut self, index: usize) {
        let node = &mut self.nodes[index];
        node.bun_alive = false;
        node.assignment = None;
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
            .filter(|index| self.nodes[*index].running.is_some())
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
                due.push(self.in_flight.swap_remove(index));
            } else {
                index += 1;
            }
        }
        for message in due {
            match message.message {
                Message::Assignment { to, assignment } => {
                    let node = &mut self.nodes[to];
                    if !node.bun_alive || node.cut_off {
                        continue;
                    }
                    let newer = node
                        .assignment
                        .as_ref()
                        .is_none_or(|current| assignment.revision >= current.revision);
                    if newer {
                        node.assignment = Some(assignment);
                    }
                }
                Message::Report(report) => {
                    if self.leader_reachable().is_some()
                        && let Some((_, reports)) = self.leader.as_mut()
                    {
                        reports.insert(report);
                    }
                }
            }
        }
    }

    fn fault(&mut self) {
        match self.rng.below(100) {
            0..=7 => {
                // An operator asks for a move.
                let target = self.rng.below(NODES as u64) as usize;
                if self.leader_reachable().is_some() {
                    let _ = self.commit(&MoveChange::Request {
                        replica: replica(),
                        source: node_id(self.council.placed_on),
                        target: node_id(target),
                        mode: MoveMode::Cold,
                        requested_by: "operator".into(),
                        at_unix_ms: self.now_unix_ms,
                    });
                }
            }
            8..=10 => {
                // An operator cancels the newest move.
                if self.leader_reachable().is_some()
                    && let Some(id) = self.council.moves.records.keys().next_back().copied()
                {
                    let _ = self.commit(&MoveChange::Cancel {
                        id,
                        reason: "operator".into(),
                        at_unix_ms: self.now_unix_ms,
                    });
                }
            }
            11 => {
                if self.leader_reachable().is_some() {
                    self.council.spec += 1;
                    self.council.revision += 1;
                }
            }
            12..=15 => {
                // The leader goes; an election follows later.
                self.leader = None;
            }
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
            41 => {
                // The clock jumps past every deadline.
                self.now_unix_ms += plan::PREPARE_DEADLINE_MS.max(plan::START_DEADLINE_MS) + 1;
            }
            _ => {}
        }
    }

    fn elect(&mut self) {
        if self.leader.is_none() && (!self.faults || self.rng.chance(30)) {
            let candidates: Vec<usize> = (0..NODES)
                .filter(|index| !self.nodes[*index].cut_off)
                .collect();
            if let Some(index) = candidates.get(self.rng.below(candidates.len() as u64) as usize) {
                self.leader = Some((*index, BTreeSet::new()));
            }
        }
    }

    fn tick(&mut self) {
        self.step += 1;
        self.now_unix_ms += STEP_MS;
        if self.faults {
            self.fault();
        }
        self.elect();
        self.deliver();
        self.leader_tick();
        for index in 0..NODES {
            self.node_tick(index);
        }
        self.check_one_runs();
    }

    fn heal(&mut self) {
        self.faults = false;
        for node in &mut self.nodes {
            node.cut_off = false;
            node.bun_alive = true;
        }
    }

    /// Every move has ended, and after a completed or cancelled one the
    /// replica runs only where the council placed it.
    fn settled(&self) -> Result<(), String> {
        if let Some(live) = self.council.moves.live().next() {
            return Err(format!("{} is still {}", live.id, live.phase));
        }
        let held = self.council.moves.holds(&replica());
        let runners: Vec<usize> = (0..NODES)
            .filter(|index| self.nodes[*index].running.is_some())
            .collect();
        if !held && runners != vec![self.council.placed_on] {
            return Err(format!(
                "placed on n{} but running on {runners:?}",
                self.council.placed_on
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
    for _ in 0..200 {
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
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn at_most_one_node_runs_the_replica_and_nothing_stale_replays(
        seed in any::<u64>(),
        fault_steps in 50u64..=600,
    ) {
        let outcome = run(seed, fault_steps);
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }
}

/// The model isn't safe merely because nothing ever moves: with no faults, a
/// move completes.
#[test]
fn a_quiet_cluster_completes_a_move() {
    let mut simulation = Simulation::new(7);
    simulation.heal();
    simulation
        .commit(&MoveChange::Request {
            replica: replica(),
            source: node_id(0),
            target: node_id(2),
            mode: MoveMode::Cold,
            requested_by: "operator".into(),
            at_unix_ms: simulation.now_unix_ms,
        })
        .unwrap();
    for _ in 0..30 {
        simulation.tick();
    }
    simulation.settled().unwrap();
    assert_eq!(simulation.council.placed_on, 2);
    let record = simulation.council.moves.records.values().next().unwrap();
    assert_eq!(record.phase, MovePhase::Completed);
    assert_eq!(
        simulation.nodes[2].running.as_ref().map(|run| run.epoch),
        Some(1)
    );
}

/// Across many seeds, the faults still let moves complete, cancel and need
/// recovery: the property test explores every outcome.
#[test]
fn the_model_reaches_every_outcome() {
    let mut seen = BTreeSet::new();
    for seed in 0..400 {
        if let Ok(phases) = run(seed, 300) {
            seen.extend(phases);
        }
    }
    for outcome in [
        MovePhase::Completed,
        MovePhase::Cancelled,
        MovePhase::RecoveryRequired,
    ] {
        assert!(seen.contains(&outcome), "no run ended {outcome}: {seen:?}");
    }
}
