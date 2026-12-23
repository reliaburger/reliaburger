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
use crate::moves::plan::{self, Course, HashingPace, ImportPace, NodeHealth};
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
    /// Each running import as this leader has followed it, from its first
    /// byte.
    imports: HashMap<MoveId, PaceWatch>,
    /// Each source's hashing as this leader has followed it, and whether
    /// the source has said it's done.
    hashes: HashMap<MoveId, (PaceWatch, bool)>,
    down_since: HashMap<NodeId, Instant>,
    down_after: Duration,
}

/// How far a node says it is: an import's bytes written (it counts no
/// entries), or a hashing's bytes read and entries described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Count {
    bytes: u64,
    entries: u64,
}

/// One import or one hashing as this leader has followed it: the furthest
/// the node has reported, and the mark its pace is measured from (#3138).
#[derive(Debug, Clone, Copy)]
struct PaceWatch {
    /// The furthest count the node has reported.
    seen: Count,
    /// When that count last grew.
    grew_at: Instant,
    /// The count at the mark.
    mark: Count,
    /// When the mark was made.
    mark_at: Instant,
}

impl PaceWatch {
    /// A watch that starts now, at `count`.
    fn starting(count: Count, now: Instant) -> Self {
        Self {
            seen: count,
            grew_at: now,
            mark: count,
            mark_at: now,
        }
    }

    fn gained(&self) -> Count {
        Count {
            bytes: self.seen.bytes.saturating_sub(self.mark.bytes),
            entries: self.seen.entries.saturating_sub(self.mark.entries),
        }
    }

    fn over_ms(&self) -> u64 {
        self.grew_at
            .saturating_duration_since(self.mark_at)
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    /// Take in a report of `count`: whether it's further than before. A
    /// count that went back isn't (a node that started again counts from
    /// zero, and the leader keeps the furthest). The mark moves up when the
    /// stretch that ends here kept to the floor.
    // TODO(#3175): a retry that counts from zero grows nothing here until
    // it passes the earlier attempt's count.
    fn grew(&mut self, count: Count, now: Instant) -> bool {
        let further = count.bytes >= self.seen.bytes
            && count.entries >= self.seen.entries
            && count != self.seen;
        if !further {
            return false;
        }
        self.seen = count;
        self.grew_at = now;
        let gained = self.gained();
        if plan::course_over(gained.bytes, gained.entries, self.over_ms()) == Course::OnCourse {
            self.mark = count;
            self.mark_at = now;
        }
        true
    }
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
            imports: HashMap::new(),
            hashes: HashMap::new(),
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
    /// before, its phase's clock starts again, so the stall deadline
    /// measures a stall, not the size of the volume. Its pace is measured
    /// too: from its first byte (or this leader's first sight of an import
    /// already under way), and again from each stretch that kept to the
    /// floor ([`ImportPace::course`]).
    ///
    /// Zero bytes is no import yet: the target waits for the source's
    /// manifests, and neither clock starts on that (#3138 review, F1).
    pub fn progressed(&mut self, id: MoveId, phase: MovePhase, bytes: u64, now: Instant) {
        if bytes == 0 {
            return;
        }
        let count = Count { bytes, entries: 0 };
        let grew = match self.imports.get_mut(&id) {
            Some(import) => import.grew(count, now),
            None => {
                self.imports.insert(id, PaceWatch::starting(count, now));
                true
            }
        };
        if grew {
            self.since.insert((id, phase), now);
        }
    }

    /// The pace of `id`'s import, once the target has reported a byte of
    /// one.
    pub fn pace(&self, id: MoveId) -> Option<ImportPace> {
        self.imports.get(&id).map(|import| ImportPace {
            bytes: import.seen.bytes,
            gained_bytes: import.gained().bytes,
            over_ms: import.over_ms(),
        })
    }

    /// The source of `id` says it has read `bytes` in `entries` entries of
    /// the move's volumes, and whether its manifests are built. Growth
    /// starts the phase's clock again, as an import's does, and the pace is
    /// measured from this leader's first sight of the hashing
    /// ([`HashingPace::course`]). Once the copy's first byte is in, the
    /// hashing is over, and a report of it moves nothing.
    pub fn hashed(
        &mut self,
        id: MoveId,
        phase: MovePhase,
        bytes: u64,
        entries: u64,
        done: bool,
        now: Instant,
    ) {
        if self.imports.contains_key(&id) {
            return;
        }
        let count = Count { bytes, entries };
        let grew = match self.hashes.get_mut(&id) {
            Some((hashing, was_done)) => {
                *was_done |= done;
                hashing.grew(count, now)
            }
            None => {
                self.hashes
                    .insert(id, (PaceWatch::starting(count, now), done));
                bytes > 0 || entries > 0
            }
        };
        if grew {
            self.since.insert((id, phase), now);
        }
    }

    /// The pace of the hashing of `id`'s volumes, once its source has
    /// reported it.
    pub fn hashing(&self, id: MoveId) -> Option<HashingPace> {
        self.hashes.get(&id).map(|(hashing, done)| HashingPace {
            bytes: hashing.seen.bytes,
            entries: hashing.seen.entries,
            gained_bytes: hashing.gained().bytes,
            gained_entries: hashing.gained().entries,
            over_ms: hashing.over_ms(),
            done: *done,
        })
    }

    /// Take in what the targets say they have imported and the sources say
    /// they have hashed. Only a move whose volumes are copying listens: a
    /// node that kept reporting growth in any other phase would otherwise
    /// restart that phase's deadline for ever, the start and health
    /// deadlines after activation included. An import's bytes are read
    /// before the hashing's counts, which stop mattering at the first byte.
    pub fn observe_reports(
        &mut self,
        records: &[MoveRecord],
        reports: &BTreeSet<MoveReport>,
        now: Instant,
    ) {
        let copying = |id: &MoveId| {
            records.iter().find(|record| {
                record.id == *id
                    && record.phase == MovePhase::SourceFenced
                    && record.carries_volumes
            })
        };
        for report in reports {
            if let MoveReport::Importing { id, bytes, .. } = report
                && let Some(record) = copying(id)
            {
                self.progressed(*id, record.phase, *bytes, now);
            }
        }
        for report in reports {
            if let MoveReport::Hashing {
                id,
                bytes,
                entries,
                done,
                ..
            } = report
                && let Some(record) = copying(id)
            {
                self.hashed(*id, record.phase, *bytes, *entries, *done, now);
            }
        }
    }

    /// Forget every clock: this node stopped leading.
    pub fn clear(&mut self) {
        self.since.clear();
        self.imports.clear();
        self.hashes.clear();
        self.down_since.clear();
    }

    fn retain(&mut self, live: &[Planned]) {
        self.imports
            .retain(|id, _| live.iter().any(|(record, _, _)| record.id == *id));
        self.hashes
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
    // Only the furthest progress of an import, and of a hashing, matters.
    let mut furthest: HashMap<MoveId, u64> = HashMap::new();
    let mut furthest_hashed: HashMap<MoveId, (bool, u64, u64)> = HashMap::new();
    for report in reports.iter() {
        match report {
            MoveReport::Importing { id, bytes, .. } => {
                let best = furthest.entry(*id).or_insert(*bytes);
                *best = (*best).max(*bytes);
            }
            MoveReport::Hashing {
                id,
                bytes,
                entries,
                done,
                ..
            } => {
                let key = (*done, *bytes, *entries);
                let best = furthest_hashed.entry(*id).or_insert(key);
                *best = (*best).max(key);
            }
            _ => {}
        }
    }
    reports.retain(|report| match report {
        MoveReport::Importing { id, bytes, .. } => furthest.get(id) == Some(bytes),
        MoveReport::Hashing {
            id,
            bytes,
            entries,
            done,
            ..
        } => furthest_hashed.get(id) == Some(&(*done, *bytes, *entries)),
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
        MoveReport::Fenced { node, .. } | MoveReport::Hashing { node, .. } => {
            *node == record.source
        }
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
        clocks.observe_reports(&records, &reports, now);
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
                        import: clocks.pace(record.id),
                        hashing: clocks.hashing(record.id),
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

    fn importing_record() -> MoveRecord {
        let mut moving = record(1);
        moving.phase = MovePhase::SourceFenced;
        moving.carries_volumes = true;
        moving.volumes = vec!["/data".into()];
        moving
    }

    fn importing(bytes: u64) -> BTreeSet<MoveReport> {
        BTreeSet::from([MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes,
        }])
    }

    static A: std::sync::LazyLock<NodeId> = std::sync::LazyLock::new(|| NodeId("a".into()));

    /// One leader round for `moving` with the target at `bytes`, as
    /// `leader_round` plans it: what the planner decides at `now`.
    fn round(
        clocks: &mut Watch,
        moving: &MoveRecord,
        bytes: u64,
        now: Instant,
        unix_ms: u64,
    ) -> Option<crate::moves::MoveChange> {
        round_with(clocks, moving, &importing(bytes), now, unix_ms)
    }

    /// The same, with whatever the nodes report.
    fn round_with(
        clocks: &mut Watch,
        moving: &MoveRecord,
        reports: &BTreeSet<MoveReport>,
        now: Instant,
        unix_ms: u64,
    ) -> Option<crate::moves::MoveChange> {
        clocks.observe_reports(std::slice::from_ref(moving), reports, now);
        let waited_ms = clocks.waited(moving, now).as_millis().try_into().unwrap();
        plan::next(
            moving,
            plan::Context {
                reports,
                spec_fingerprint: Some("v1"),
                placed_on: Some(&*A),
                source: NodeHealth::Up,
                target: NodeHealth::Up,
                waited_ms,
                now_unix_ms: unix_ms,
                import: clocks.pace(moving.id),
                hashing: clocks.hashing(moving.id),
            },
        )
    }

    /// What the nodes report while the source hashes: the source its
    /// counts, the target that it has written nothing yet.
    fn hashing(bytes: u64, entries: u64, done: bool) -> BTreeSet<MoveReport> {
        BTreeSet::from([
            MoveReport::Hashing {
                id: MoveId(1),
                node: NodeId("a".into()),
                bytes,
                entries,
                done,
            },
            MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes: 0,
            },
        ])
    }

    const MINUTE: Duration = Duration::from_secs(60);

    /// #3138 review, F1: the source hashes the whole volume before the
    /// target can write a byte. A 150 GB volume at 150 MB a second takes
    /// about 17 minutes; the stall deadline used to run through all of
    /// them and cancel the move at the tenth. Hashing that keeps growing
    /// keeps the deadline away, and the copy after it starts a fresh
    /// stretch.
    #[test]
    fn a_volume_that_takes_17_minutes_to_hash_is_not_cancelled() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let mut moving = importing_record();
        assert_eq!(round(&mut clocks, &moving, 0, start, 1), None);
        for minute in 1..=17 {
            let reports = hashing(minute * (9 << 30), minute * 100, minute == 17);
            let now = start + MINUTE * minute as u32;
            assert_eq!(
                round_with(&mut clocks, &moving, &reports, now, 1 + minute * 60_000),
                None,
                "minute {minute} of the hashing"
            );
            assert_eq!(clocks.pace(MoveId(1)), None, "no byte copied yet");
        }
        // The copy: its first megabyte, then a gibibyte a minute.
        let mut reports = hashing(17 * (9 << 30), 1_700, true);
        for minute in 18..=45u64 {
            let bytes = (1 << 20) + (minute - 18) * (1 << 30);
            reports.insert(MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes,
            });
            let now = start + MINUTE * minute as u32;
            match round_with(&mut clocks, &moving, &reports, now, 1 + minute * 60_000) {
                None => {}
                Some(crate::moves::MoveChange::Progress {
                    bytes, at_unix_ms, ..
                }) => {
                    moving.imported_bytes = bytes;
                    moving.changed_at_unix_ms = at_unix_ms;
                }
                Some(other) => panic!("minute {minute}: {other:?}"),
            }
        }
        assert!(moving.imported_bytes > 20 << 30, "{moving:?}");
    }

    /// The reviewer's case for the floor: the first megabyte arrives more
    /// than ten minutes after the leader first saw the import. Measured
    /// from first sight that is a megabyte in 17 minutes, a trickle; the
    /// stretch starts at the first byte, so it's the start of a copy.
    #[test]
    fn the_floors_first_stretch_starts_at_the_first_byte_not_at_first_sight() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        clocks.progressed(MoveId(1), MovePhase::SourceFenced, 0, start);
        assert_eq!(clocks.pace(MoveId(1)), None, "nothing to measure yet");
        let first = start + MINUTE * 17;
        clocks.progressed(MoveId(1), MovePhase::SourceFenced, 1 << 20, first);
        assert_eq!(
            clocks.pace(MoveId(1)),
            Some(ImportPace {
                bytes: 1 << 20,
                gained_bytes: 0,
                over_ms: 0
            })
        );
        // A slow but working link, 100 KiB a second, a minute later: six
        // megabytes since first sight would be far under the floor.
        let later = first + MINUTE;
        clocks.progressed(
            MoveId(1),
            MovePhase::SourceFenced,
            (1 << 20) + 60 * 100 * 1024,
            later,
        );
        let pace = clocks.pace(MoveId(1)).unwrap();
        assert_eq!(pace.over_ms, 60_000);
        assert_eq!(pace.course(), Course::Measuring);
    }

    /// A slow link straight after a hash of nine minutes: the copy isn't
    /// judged over the nine minutes it couldn't start in.
    #[test]
    fn a_slow_but_working_copy_after_a_long_hash_is_not_cancelled() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        assert_eq!(round(&mut clocks, &moving, 0, start, 1), None);
        for minute in 1..=9 {
            let reports = hashing(minute << 30, minute, minute == 9);
            let now = start + MINUTE * minute as u32;
            assert_eq!(round_with(&mut clocks, &moving, &reports, now, 2), None);
        }
        // 100 KiB a second: above the floor, far below what ten minutes
        // from first sight would have asked of its first minutes.
        for minute in 10..=40u64 {
            let mut reports = hashing(9 << 30, 9, true);
            reports.insert(MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes: (minute - 9) * 60 * 100 * 1024,
            });
            let now = start + MINUTE * minute as u32;
            let change = round_with(&mut clocks, &moving, &reports, now, 2);
            assert!(
                !matches!(change, Some(crate::moves::MoveChange::Cancel { .. })),
                "minute {minute}: {change:?}"
            );
        }
    }

    /// Hashing that stops growing is a stall like any other: ten minutes
    /// after its last growth the move is cancelled, and the reason says
    /// the source was hashing, not that a copy stalled.
    #[test]
    fn a_hash_that_stops_progressing_is_cancelled_and_the_reason_says_hashing() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        assert_eq!(round(&mut clocks, &moving, 0, start, 1), None);
        for minute in 1..=3 {
            let reports = hashing(minute * (5 << 30) / 3, minute * 100, false);
            let now = start + MINUTE * minute as u32;
            assert_eq!(round_with(&mut clocks, &moving, &reports, now, 2), None);
        }
        let stuck = hashing(5 << 30, 300, false);
        let deadline = start + MINUTE * 3 + Duration::from_millis(plan::PREPARE_DEADLINE_MS);
        assert_eq!(
            round_with(&mut clocks, &moving, &stuck, deadline, 3),
            None,
            "ten minutes from the last growth, not from first sight"
        );
        let Some(crate::moves::MoveChange::Cancel { reason, .. }) = round_with(
            &mut clocks,
            &moving,
            &stuck,
            deadline + Duration::from_secs(1),
            4,
        ) else {
            panic!("a stalled hash must cancel the move");
        };
        assert_eq!(
            reason,
            "source a was still hashing default/web-0's volumes and hashed nothing more for 10 \
             minutes (5.0 GiB and 300 entries so far); the copy to b hadn't started"
        );
    }

    /// A hash that finished, and a target that then never wrote a byte: the
    /// stall deadline as it always was, ten minutes after the hash's last
    /// growth, with its own reason.
    #[test]
    fn a_copy_that_never_starts_after_the_hash_is_the_plain_stall() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        assert_eq!(round(&mut clocks, &moving, 0, start, 1), None);
        let built = hashing(4096, 3, true);
        assert_eq!(
            round_with(&mut clocks, &moving, &built, start + MINUTE, 2),
            None
        );
        let late = start + MINUTE + Duration::from_millis(plan::PREPARE_DEADLINE_MS + 1);
        let Some(crate::moves::MoveChange::Cancel { reason, .. }) =
            round_with(&mut clocks, &moving, &built, late, 3)
        else {
            panic!("a stall still cancels");
        };
        assert_eq!(reason, "it stayed source-fenced within 10 minutes");
    }

    /// A hash that trickles is the same hole as a copy that does: a few
    /// bytes every five minutes would keep the stall clock away for ever.
    /// The floor ends it at the first growth after a whole window.
    #[test]
    fn a_hash_that_trickles_is_cancelled_by_the_floor() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        let mut cancelled = None;
        for step in 0..=10u64 {
            let reports = hashing(7 * (step + 1), 1, false);
            let now = start + MINUTE * 5 * step as u32;
            match round_with(&mut clocks, &moving, &reports, now, 2) {
                None => {}
                Some(crate::moves::MoveChange::Cancel { reason, .. }) => {
                    cancelled = Some((step, reason));
                    break;
                }
                Some(other) => panic!("step {step}: {other:?}"),
            }
        }
        let (step, reason) = cancelled.expect("a trickling hash must be cancelled");
        assert_eq!(step, 2, "ten minutes after this leader first saw it");
        assert_eq!(
            reason,
            "source a hashed only 14 B and 0 entries of default/web-0's volumes in 10 minutes \
             (21 B and 1 entry so far), under the floor of 64 KiB or one entry a second; the \
             copy to b hadn't started"
        );
    }

    /// A volume of many tiny files is all entries and hardly any bytes. One
    /// entry a second keeps to the floor; bytes alone would have called
    /// this healthy disk slow.
    #[test]
    fn a_hash_of_many_tiny_files_is_on_course_by_its_entries() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        for minute in 0..=120u64 {
            let reports = hashing(minute * 600, minute * 60, false);
            let now = start + MINUTE * minute as u32;
            assert_eq!(
                round_with(&mut clocks, &moving, &reports, now, 2),
                None,
                "minute {minute}"
            );
        }
    }

    /// A new leader has no marks: it starts a fresh window at its first
    /// sight of the hashing, wherever the counts stand, as it does for an
    /// import.
    #[test]
    fn a_new_leader_measures_the_hashing_from_its_own_first_sight() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        clocks.waited(&moving, start);
        let later = start + MINUTE * 9;
        clocks.hashed(
            MoveId(1),
            MovePhase::SourceFenced,
            40 << 30,
            900,
            false,
            later,
        );
        assert_eq!(
            clocks.hashing(MoveId(1)),
            Some(HashingPace {
                bytes: 40 << 30,
                entries: 900,
                gained_bytes: 0,
                gained_entries: 0,
                over_ms: 0,
                done: false,
            })
        );
        assert_eq!(
            clocks.waited(&moving, later),
            Duration::ZERO,
            "hashing under way is progress"
        );
        clocks.clear();
        assert_eq!(clocks.hashing(MoveId(1)), None);
    }

    /// Only a move whose volumes are copying listens to `Hashing`, and only
    /// until the copy's first byte: a source that kept reporting growth
    /// later would otherwise hold a stalled copy's deadline off for ever.
    #[test]
    fn hashing_reports_restart_no_clock_outside_the_import_or_once_the_copy_has_begun() {
        let start = Instant::now();
        let later = start + Duration::from_secs(300);
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::StateReady,
            MovePhase::ActivationAuthorised,
            MovePhase::Active,
            MovePhase::SourceIndependent,
            MovePhase::RecoveryRequired,
        ] {
            let mut clocks = Watch::default();
            let mut moving = importing_record();
            moving.phase = phase;
            clocks.waited(&moving, start);
            clocks.observe_reports(
                std::slice::from_ref(&moving),
                &hashing(1 << 30, 10, false),
                later,
            );
            assert_eq!(
                clocks.waited(&moving, later),
                Duration::from_secs(300),
                "{phase}"
            );
            assert_eq!(clocks.hashing(MoveId(1)), None, "{phase}");
        }
        // The hashing itself does.
        let mut clocks = Watch::default();
        let moving = importing_record();
        clocks.waited(&moving, start);
        clocks.observe_reports(
            std::slice::from_ref(&moving),
            &hashing(1 << 30, 10, false),
            later,
        );
        assert_eq!(clocks.waited(&moving, later), Duration::ZERO);
        // Not once the copy has begun.
        clocks.observe_reports(std::slice::from_ref(&moving), &importing(4096), later);
        let much_later = later + Duration::from_secs(300);
        let mut both = hashing(2 << 30, 20, false);
        both.insert(MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes: 4096,
        });
        clocks.observe_reports(std::slice::from_ref(&moving), &both, much_later);
        assert_eq!(
            clocks.waited(&moving, much_later),
            Duration::from_secs(300),
            "the copy has begun: only its bytes count"
        );
    }

    /// `Hashing` comes from the source, and only its furthest count is
    /// kept.
    #[test]
    fn hashing_reports_come_from_the_source_and_only_the_furthest_is_kept() {
        let report = |node: &str, bytes, entries, done| MoveReport::Hashing {
            id: MoveId(1),
            node: NodeId(node.into()),
            bytes,
            entries,
            done,
        };
        let mut reports = BTreeSet::from([
            report("a", 10, 1, false),
            report("a", 30, 3, false),
            report("a", 30, 3, true),
            report("a", 20, 2, false),
            // The target can't speak for the source's disk.
            report("b", 1 << 40, 9, false),
        ]);
        let mut moving = record(1);
        moving.phase = MovePhase::SourceFenced;
        prune_reports(&mut reports, &[moving]);
        assert_eq!(reports, BTreeSet::from([report("a", 30, 3, true)]));
    }

    /// Drive an import that gains `gain(step)` bytes in each `step_secs`
    /// for up to `steps`, committing progress to the record as the council
    /// would. `Some((step, reason))` when the leader cancels it.
    fn drive(
        step_secs: u64,
        steps: u64,
        mut gain: impl FnMut(u64) -> u64,
    ) -> (MoveRecord, Option<(u64, String)>) {
        use crate::moves::MoveChange;
        let mut clocks = Watch::default();
        let start = Instant::now();
        let mut moving = importing_record();
        let mut bytes = 0;
        assert_eq!(round(&mut clocks, &moving, bytes, start, 1), None);
        for step in 1..=steps {
            bytes += gain(step);
            let now = start + Duration::from_secs(step * step_secs);
            let unix_ms = 1 + step * step_secs * 1000;
            match round(&mut clocks, &moving, bytes, now, unix_ms) {
                None => {}
                Some(MoveChange::Progress {
                    bytes, at_unix_ms, ..
                }) => {
                    moving.imported_bytes = bytes;
                    moving.changed_at_unix_ms = at_unix_ms;
                }
                Some(MoveChange::Cancel { reason, .. }) => return (moving, Some((step, reason))),
                Some(other) => panic!("step {step}: {other:?}"),
            }
        }
        (moving, None)
    }

    /// #3138, the hole itself: a few bytes every five minutes kept the
    /// stall clock and the record's clock fresh for ever. Now the leader
    /// cancels at the first growth a whole window after the first byte,
    /// and the record never heard of the trickle.
    #[test]
    fn a_few_bytes_every_five_minutes_is_cancelled_at_the_first_whole_window() {
        let (record, cancelled) = drive(300, 1_000, |_| 7);
        let (step, reason) = cancelled.expect("a trickle must be cancelled");
        assert_eq!(step, 3, "ten minutes after the first bytes, at step 1");
        assert_eq!(
            reason,
            "target b wrote only 14 B of default/web-0's volumes in 10 minutes (21 B so far), \
             under the floor of 64 KiB a second"
        );
        assert_eq!(record.imported_bytes, 0);
        assert_eq!(
            record.changed_at_unix_ms, 1,
            "the record's clock never moved"
        );
    }

    /// A healthy copy on slow hardware is far above the floor, and so is one
    /// that runs at the floor itself for a 30 GiB volume: five and a half
    /// days, never cancelled, and committed to the record all the way.
    #[test]
    fn a_large_volume_at_the_floor_is_never_cancelled() {
        let step_secs = 30;
        let per_step = plan::IMPORT_FLOOR_BYTES_PER_SECOND * step_secs;
        let steps = (30 << 30) / per_step + 1;
        let (record, cancelled) = drive(step_secs, steps, |_| per_step);
        assert_eq!(cancelled, None);
        assert!(record.imported_bytes >= (30 << 30) - 2 * 20 * per_step);
    }

    /// A pause shorter than the stall deadline is forgiven when the
    /// stretch as a whole kept to the floor: the pace is an average over
    /// at least a window, not a reading.
    #[test]
    fn a_burst_then_a_pause_is_on_course_while_the_average_holds() {
        let floor = plan::import_floor_bytes(plan::IMPORT_WINDOW_MS);
        // Each ten minutes: everything in the first, then nine quiet ones.
        let (_, cancelled) = drive(60, 120, |step| if step % 10 == 1 { floor } else { 0 });
        assert_eq!(cancelled, None);
    }

    /// The bytes of a small volume, or the last of a large one, are in
    /// well before a window is up, and then nothing grows while the target
    /// syncs and writes its receipt. That is never a trickle: only the
    /// stall deadline runs, as it did before the floor.
    #[test]
    fn an_import_whose_bytes_are_all_in_is_judged_by_the_stall_clock_alone() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        assert_eq!(round(&mut clocks, &moving, 0, start, 1), None);
        let minute = Duration::from_secs(60);
        assert_eq!(round(&mut clocks, &moving, 4096, start + minute, 2), None);
        // Nine and a half minutes of syncing later it's still alive...
        let late = start + minute + Duration::from_millis(plan::IMPORT_WINDOW_MS)
            - Duration::from_secs(30);
        assert_eq!(round(&mut clocks, &moving, 4096, late, 3), None);
        // ...and a stall ends it with the stall's reason, not the floor's.
        let stalled =
            start + minute + Duration::from_millis(plan::IMPORT_WINDOW_MS) + Duration::from_secs(1);
        let Some(crate::moves::MoveChange::Cancel { reason, .. }) =
            round(&mut clocks, &moving, 4096, stalled, 4)
        else {
            panic!("a stall still cancels");
        };
        assert_eq!(reason, "it stayed source-fenced within 10 minutes");
    }

    /// A new leader measures on its own watch, like every other deadline:
    /// it marks at its first sight of an import under way, wherever that
    /// stands, and judges a whole window later.
    #[test]
    fn a_new_leader_measures_an_import_from_its_own_first_sight() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        let window = Duration::from_millis(plan::IMPORT_WINDOW_MS);
        // The old leader saw 40 GiB arrive; this one starts at 40 GiB.
        clocks.progressed(MoveId(1), MovePhase::SourceFenced, 40 << 30, start);
        assert_eq!(
            clocks.pace(MoveId(1)),
            Some(ImportPace {
                bytes: 40 << 30,
                gained_bytes: 0,
                over_ms: 0
            }),
            "what came before its watch isn't its gain"
        );
        let trickled = (40 << 30) + 100;
        assert_eq!(
            round(&mut clocks, &moving, trickled, start + window / 2, 5),
            None
        );
        let change = round(&mut clocks, &moving, trickled + 100, start + window, 6);
        assert!(
            matches!(change, Some(crate::moves::MoveChange::Cancel { .. })),
            "{change:?}"
        );
        // And a node that stops leading forgets, as it does every clock.
        clocks.clear();
        assert_eq!(clocks.pace(MoveId(1)), None);
    }

    /// Only a move whose volumes are copying listens to `Importing`. A
    /// target that kept reporting growth after activation would otherwise
    /// hold the start and health deadlines off for ever.
    #[test]
    fn importing_reports_restart_no_clock_outside_the_import() {
        let start = Instant::now();
        let later = start + Duration::from_secs(300);
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::StateReady,
            MovePhase::ActivationAuthorised,
            MovePhase::Active,
            MovePhase::SourceIndependent,
            MovePhase::RecoveryRequired,
        ] {
            let mut clocks = Watch::default();
            let mut moving = importing_record();
            moving.phase = phase;
            clocks.waited(&moving, start);
            clocks.observe_reports(std::slice::from_ref(&moving), &importing(1 << 30), later);
            assert_eq!(
                clocks.waited(&moving, later),
                Duration::from_secs(300),
                "{phase}"
            );
            assert_eq!(clocks.pace(MoveId(1)), None, "{phase}");
        }
        // Nor a move that carries no volume.
        let mut clocks = Watch::default();
        let mut bare = importing_record();
        bare.carries_volumes = false;
        clocks.waited(&bare, start);
        clocks.observe_reports(std::slice::from_ref(&bare), &importing(1 << 30), later);
        assert_eq!(clocks.waited(&bare, later), Duration::from_secs(300));
        // The import itself does.
        let mut clocks = Watch::default();
        let moving = importing_record();
        clocks.waited(&moving, start);
        clocks.observe_reports(std::slice::from_ref(&moving), &importing(1 << 30), later);
        assert_eq!(clocks.waited(&moving, later), Duration::ZERO);
    }

    proptest::proptest! {
        /// An import that gains at least the floor's share in every
        /// 30-second step is never cancelled, whatever else it does.
        #[test]
        fn an_import_at_or_above_the_floor_is_never_cancelled(
            extra in proptest::collection::vec(0u64..(64 << 20), 1..200),
        ) {
            let step_secs = 30;
            let share = plan::IMPORT_FLOOR_BYTES_PER_SECOND * step_secs;
            let steps = extra.len() as u64;
            let (_, cancelled) = drive(step_secs, steps, |step| share + extra[step as usize - 1]);
            proptest::prop_assert_eq!(cancelled, None);
        }

        /// An import that keeps growing but stays under the floor in every
        /// step always ends, and soon: at the first growth a whole window
        /// after its first bytes (step 1), with the floor's reason. The
        /// record's clock never moves.
        #[test]
        fn an_import_that_stays_below_the_floor_always_ends(
            gains in proptest::collection::vec(1u64..(64 * 1024 * 30), 40..80),
        ) {
            let step_secs = 30;
            let window_steps = plan::IMPORT_WINDOW_MS / 1000 / step_secs;
            let (record, cancelled) = drive(step_secs, gains.len() as u64, |step| gains[step as usize - 1]);
            let (step, reason) = cancelled.expect("a trickle must be cancelled");
            proptest::prop_assert_eq!(step, window_steps + 1);
            proptest::prop_assert!(reason.contains("under the floor of 64 KiB a second"), "{}", reason);
            proptest::prop_assert_eq!(record.changed_at_unix_ms, 1);
        }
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
