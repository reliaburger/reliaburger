//! The leader's move loop (#657).
//!
//! Every node runs [`run_move_leader`]; only the leader acts. Each round it
//! reads the moves that hold a replica from the council (in flight, or
//! needing recovery), asks [`crate::moves::plan::next`] for each one's next
//! step from the reports nodes have sent and how it sees the source and
//! target, and writes it. A refused write is a stale plan: the next round
//! plans again from fresh state.
//!
//! The reports live in memory ([`CouncilNode::move_reports`]). A new leader
//! starts with none and learns them within a reconciler pass, since every
//! node sends its reports again on each pass while they hold. So do the
//! deadline timers: this leader starts each one when it first sees a move in
//! a phase, and forgets them all when it stops leading.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::council::node::CouncilNode;
use crate::council::types::{CouncilResponse, RaftRequest};
use crate::meat::NodeId;
use crate::moves::node::MoveReport;
use crate::moves::plan::{self, NodeHealth};
use crate::moves::{MoveId, MovePhase, MoveRecord};
use crate::mustard::membership::MembershipSnapshot;
use crate::mustard::state::NodeState;

/// How often the leader looks at its moves.
pub const ROUND_EVERY: Duration = Duration::from_secs(1);

/// How long gossip must have called a node dead (or gone) before the
/// leader treats it as down. SWIM marks a node Suspect after a missed probe
/// and Dead only after its suspicion timeout, so a node that's merely Suspect
/// is never down here; on top of that, a Dead verdict must hold for this
/// long in this leader's own view. That rides out a gossip blip, and a new
/// leader whose view of the members hasn't settled yet, without cancelling
/// or releasing every move at once. Thirty seconds is a few suspicion
/// timeouts: long next to a blip, short next to the ten-minute deadlines.
pub const DOWN_AFTER: Duration = Duration::from_secs(30);

/// The most reports the leader keeps. Every report names a move that holds
/// a replica and a node it involves, so a cluster needs a handful per move.
pub const MAX_REPORTS: usize = 4096;

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// One move the leader plans for: the record, the app's spec fingerprint,
/// and where its replica is placed.
type Planned = (MoveRecord, Option<String>, Option<NodeId>);

/// When this leader first saw each move in its current phase, and each node
/// down.
#[derive(Debug)]
pub struct Watch {
    since: HashMap<(MoveId, MovePhase), Instant>,
    /// The furthest import progress this leader has seen per move.
    progress: HashMap<MoveId, u64>,
    down_since: HashMap<NodeId, Instant>,
    down_after: Duration,
}

impl Default for Watch {
    fn default() -> Self {
        Self::with_down_after(DOWN_AFTER)
    }
}

impl Watch {
    /// A watch that treats a node as down once gossip has called it dead
    /// for `down_after` (tests pass zero).
    pub fn with_down_after(down_after: Duration) -> Self {
        Self {
            since: HashMap::new(),
            progress: HashMap::new(),
            down_since: HashMap::new(),
            down_after,
        }
    }

    /// Whether `node` has been dead or gone (not in `not_dead`) for at
    /// least [`DOWN_AFTER`] in this leader's view.
    pub(crate) fn down(&mut self, node: &NodeId, not_dead: &[NodeId], now: Instant) -> bool {
        if not_dead.contains(node) {
            self.down_since.remove(node);
            return false;
        }
        let since = *self.down_since.entry(node.clone()).or_insert(now);
        now.saturating_duration_since(since) >= self.down_after
    }

    /// How long this leader has watched `record` in its phase, starting the
    /// clock now if it hasn't before.
    pub fn waited(&mut self, record: &MoveRecord, now: Instant) -> Duration {
        let started = *self.since.entry((record.id, record.phase)).or_insert(now);
        now.saturating_duration_since(started)
    }

    /// The import of `id` has reached `bytes`: if that's further than
    /// before, its phase's clock starts again, so the deadline measures a
    /// stall, not the size of the volume.
    pub fn progressed(&mut self, id: MoveId, phase: MovePhase, bytes: u64, now: Instant) {
        let seen = self.progress.entry(id).or_insert(0);
        if bytes > *seen {
            *seen = bytes;
            self.since.insert((id, phase), now);
        }
    }

    /// Forget every clock: this node stopped leading.
    pub fn clear(&mut self) {
        self.since.clear();
        self.progress.clear();
        self.down_since.clear();
    }

    fn retain(&mut self, live: &[Planned]) {
        self.progress
            .retain(|id, _| live.iter().any(|(record, _, _)| record.id == *id));
        self.since.retain(|(id, phase), _| {
            live.iter()
                .any(|(record, _, _)| record.id == *id && record.phase == *phase)
        });
    }
}

/// The leader's loop. Every node runs it; followers only wait.
pub async fn run_move_leader(
    council: Arc<CouncilNode>,
    membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    shutdown: CancellationToken,
) {
    let mut interval = tokio::time::interval(ROUND_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut clocks = Watch::default();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        // Copy what's needed out of the borrow in one statement. Suspect
        // isn't dead: only Dead and Left (or gone from the table) count.
        let not_dead: Vec<NodeId> = membership_rx
            .borrow()
            .iter()
            .filter(|member| matches!(member.state, NodeState::Alive | NodeState::Suspect))
            .map(|member| member.node_id.clone())
            .collect();
        leader_round(&council, &not_dead, &mut clocks).await;
    }
}

/// Keep only the reports a live move can use: about a move that holds a
/// replica, from that move's source (`Fenced`) or target (the rest). Bound
/// the set.
pub fn prune_reports(reports: &mut BTreeSet<MoveReport>, live: &[MoveRecord]) {
    reports.retain(|report| {
        live.iter()
            .any(|record| record.id == report.id() && report_fits(report, record))
    });
    // Only the latest progress of an import matters.
    let mut furthest: HashMap<MoveId, u64> = HashMap::new();
    for report in reports.iter() {
        if let MoveReport::Importing { id, bytes, .. } = report {
            let best = furthest.entry(*id).or_insert(*bytes);
            *best = (*best).max(*bytes);
        }
    }
    reports.retain(|report| match report {
        MoveReport::Importing { id, bytes, .. } => furthest.get(id) == Some(bytes),
        _ => true,
    });
    while reports.len() > MAX_REPORTS {
        reports.pop_first();
    }
}

/// The longest reason a node may give for refusing a move.
pub const MAX_REFUSAL_BYTES: usize = 512;

/// Whether `report` comes from the node its kind must come from in
/// `record`.
pub fn report_fits(report: &MoveReport, record: &MoveRecord) -> bool {
    match report {
        MoveReport::Fenced { node, .. } => *node == record.source,
        // Either node may refuse; its reason lands in the council's record,
        // so it must be short.
        MoveReport::Refused { node, reason, .. } => {
            (*node == record.source || *node == record.target) && reason.len() <= MAX_REFUSAL_BYTES
        }
        MoveReport::Prepared { node, .. }
        | MoveReport::Started { node, .. }
        | MoveReport::Imported { node, .. }
        | MoveReport::Importing { node, .. }
        | MoveReport::Healthy { node, .. } => *node == record.target,
    }
}

/// One pass of the leader's loop. `not_dead` are the nodes gossip doesn't
/// call dead or gone (alive or merely suspect).
pub async fn leader_round(council: &CouncilNode, not_dead: &[NodeId], clocks: &mut Watch) {
    // A background loop: a round followers answer late only skips a tick
    // (#1393).
    if !council.is_leader().await {
        clocks.clear();
        return;
    }
    let (live, cordoned, retired) = council
        .read_desired(|desired| {
            let live: Vec<Planned> = desired
                .moves
                .records
                .values()
                .filter(|record| {
                    desired.moves.holds(&record.replica)
                        && desired
                            .moves
                            .latest_for(&record.replica)
                            .is_some_and(|latest| latest.id == record.id)
                })
                .map(|record| {
                    let fingerprint = desired
                        .apps
                        .get(&record.replica.app)
                        .map(crate::meat::deploy_types::rollout_fingerprint);
                    let placed_on = desired
                        .scheduling
                        .get(&record.replica.app)
                        .and_then(|placements| {
                            placements
                                .iter()
                                .find(|placement| placement.ordinal == record.replica.ordinal)
                        })
                        .map(|placement| placement.node_id.clone());
                    (record.clone(), fingerprint, placed_on)
                })
                .collect();
            let involved: BTreeSet<String> = live
                .iter()
                .flat_map(|(record, _, _)| [record.source.0.clone(), record.target.0.clone()])
                .collect();
            let cordoned: BTreeSet<String> = involved
                .iter()
                .filter(|node| desired.cordons.is_cordoned(node))
                .cloned()
                .collect();
            let retired: BTreeSet<String> = involved
                .iter()
                .filter(|node| desired.security_state.crl.retired_nodes.contains_key(*node))
                .cloned()
                .collect();
            (live, cordoned, retired)
        })
        .await;
    let records: Vec<MoveRecord> = live.iter().map(|(record, _, _)| record.clone()).collect();
    clocks.retain(&live);
    let now = Instant::now();
    let mut health_of = std::collections::BTreeMap::new();
    for (record, _, _) in &live {
        for node in [&record.source, &record.target] {
            if health_of.contains_key(node) {
                continue;
            }
            let health = if retired.contains(&node.0) {
                NodeHealth::Retired
            } else if clocks.down(node, not_dead, now) {
                NodeHealth::Down
            } else if cordoned.contains(&node.0) {
                NodeHealth::Cordoned
            } else {
                NodeHealth::Up
            };
            health_of.insert(node.clone(), health);
        }
    }
    let health = |node: &NodeId| health_of.get(node).copied().unwrap_or(NodeHealth::Up);
    let changes: Vec<_> = {
        let mut reports = council.move_reports().lock().await;
        prune_reports(&mut reports, &records);
        for report in reports.iter() {
            if let MoveReport::Importing { id, bytes, .. } = report
                && let Some((record, _, _)) = live.iter().find(|(record, _, _)| record.id == *id)
            {
                clocks.progressed(*id, record.phase, *bytes, now);
            }
        }
        live.iter()
            .filter_map(|(record, fingerprint, placed_on)| {
                let waited_ms = clocks
                    .waited(record, now)
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX);
                plan::next(
                    record,
                    plan::Context {
                        reports: &reports,
                        spec_fingerprint: fingerprint.as_deref(),
                        placed_on: placed_on.as_ref(),
                        source: health(&record.source),
                        target: health(&record.target),
                        waited_ms,
                        now_unix_ms: now_unix_ms(),
                    },
                )
            })
            .collect()
    };
    for change in changes {
        let described = describe(&change);
        match council
            .write_within(Duration::from_secs(3), RaftRequest::Move(Box::new(change)))
            .await
        {
            Ok(CouncilResponse::Refused { reason }) => {
                crate::diag!("moves: refused {described}: {reason}");
            }
            Ok(_) => crate::diag!("moves: {described}"),
            Err(error) => {
                crate::diag!("moves: could not write {described}: {error}");
                return;
            }
        }
    }
}

fn describe(change: &crate::moves::MoveChange) -> String {
    use crate::moves::MoveChange;
    match change {
        MoveChange::Request {
            replica, target, ..
        } => format!("move {replica} to {target}"),
        MoveChange::Advance { id, to, .. } => format!("{id} is {to}"),
        MoveChange::Progress { id, bytes, .. } => format!("{id} imported {bytes} bytes so far"),
        MoveChange::Cancel { id, reason, .. } => format!("{id} cancelled: {reason}"),
        MoveChange::RecoveryRequired { id, reason, .. } => {
            format!("{id} needs recovery: {reason}")
        }
        MoveChange::Resolve { id, reason, .. } => format!("{id} released: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;
    use crate::moves::{MoveMode, Replica};

    fn record(id: u64) -> MoveRecord {
        MoveRecord {
            id: MoveId(id),
            replica: Replica {
                app: AppId::new("web", "default"),
                ordinal: 0,
            },
            source: NodeId("a".into()),
            target: NodeId("b".into()),
            mode: MoveMode::Cold,
            epoch: 0,
            spec_fingerprint: "v1".into(),
            phase: MovePhase::Prepared,
            carries_volumes: false,
            volumes: Vec::new(),
            requested_by: "alice".into(),
            cause: crate::moves::MoveCause::Operator,
            requested_at_unix_ms: 1,
            changed_at_unix_ms: 1,
            imported_bytes: 0,
            sized_volumes: false,
            reason: None,
            stopped_in: None,
        }
    }

    #[test]
    fn reports_about_unknown_moves_or_from_the_wrong_node_are_dropped() {
        let mut reports = BTreeSet::from([
            MoveReport::Fenced {
                id: MoveId(1),
                epoch: 0,
                node: NodeId("a".into()),
            },
            // Fenced must come from the source.
            MoveReport::Fenced {
                id: MoveId(1),
                epoch: 0,
                node: NodeId("b".into()),
            },
            // Prepared must come from the target.
            MoveReport::Prepared {
                id: MoveId(1),
                node: NodeId("c".into()),
            },
            // No such move.
            MoveReport::Prepared {
                id: MoveId(9),
                node: NodeId("b".into()),
            },
        ]);
        prune_reports(&mut reports, &[record(1)]);
        assert_eq!(reports.len(), 1);
        prune_reports(&mut reports, &[]);
        assert!(reports.is_empty(), "nothing live keeps nothing");
    }

    #[test]
    fn a_clock_starts_when_this_leader_first_sees_a_phase() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let mut moving = record(1);
        assert_eq!(clocks.waited(&moving, start), Duration::ZERO);
        let later = start + Duration::from_secs(30);
        assert_eq!(clocks.waited(&moving, later), Duration::from_secs(30));
        moving.phase = MovePhase::SourceFenced;
        assert_eq!(clocks.waited(&moving, later), Duration::ZERO, "a new phase");
        clocks.clear();
        assert_eq!(
            clocks.waited(&moving, later + Duration::from_secs(5)),
            Duration::ZERO
        );
    }

    #[test]
    fn a_node_is_down_only_once_gossip_has_called_it_dead_for_a_while() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let b = NodeId("b".into());
        assert!(
            !clocks.down(&b, std::slice::from_ref(&b), start),
            "alive or suspect"
        );
        assert!(!clocks.down(&b, &[], start), "dead, but only just");
        assert!(!clocks.down(&b, &[], start + DOWN_AFTER / 2));
        assert!(clocks.down(&b, &[], start + DOWN_AFTER));
        // Back again: the clock starts over.
        assert!(!clocks.down(&b, std::slice::from_ref(&b), start + DOWN_AFTER));
        assert!(!clocks.down(&b, &[], start + DOWN_AFTER * 2 - Duration::from_secs(1)));
    }

    #[test]
    fn an_import_that_progresses_keeps_its_deadline_away() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let mut moving = record(1);
        moving.phase = MovePhase::SourceFenced;
        clocks.waited(&moving, start);
        let later = start + Duration::from_secs(300);
        clocks.progressed(MoveId(1), MovePhase::SourceFenced, 1 << 30, later);
        assert_eq!(
            clocks.waited(&moving, later),
            Duration::ZERO,
            "progress restarts it"
        );
        let stalled = later + Duration::from_secs(60);
        clocks.progressed(MoveId(1), MovePhase::SourceFenced, 1 << 30, stalled);
        assert_eq!(
            clocks.waited(&moving, stalled),
            Duration::from_secs(60),
            "the same progress doesn't"
        );
    }

    #[test]
    fn only_an_imports_latest_progress_is_kept() {
        let report = |bytes| MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes,
        };
        let mut reports = BTreeSet::from([report(10), report(30), report(20)]);
        prune_reports(&mut reports, &[record(1)]);
        assert_eq!(reports, BTreeSet::from([report(30)]));
    }
}
