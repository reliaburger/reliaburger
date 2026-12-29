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
use crate::moves::writer_lease::WriterContacts;
use crate::moves::{MoveId, MovePhase, MoveRecord, Replica};
use crate::moves::{Transfer, TransferStage};
use crate::mustard::membership::MembershipSnapshot;
use crate::mustard::state::NodeState;

/// How often the leader looks at its moves.
pub const ROUND_EVERY: Duration = Duration::from_secs(1);

/// How long gossip must have called a node dead (or gone) before the
/// leader treats it as down. SWIM marks a node Suspect after a missed probe
/// and Dead only after its suspicion timeout, so a node that's merely Suspect
/// is never down here; on top of that, a Dead verdict must hold for this
/// long in this node's own view of gossip, timed from when gossip first
/// called the node dead (#3310). That rides out a gossip blip, and a node
/// that has only just started and whose view of the members hasn't settled
/// yet, without cancelling or releasing every move at once. Thirty seconds
/// is a few suspicion timeouts: long next to a blip, short next to the
/// ten-minute deadlines.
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

/// One move the leader plans for, as council state has it.
#[derive(Debug, Clone)]
struct Planned {
    record: MoveRecord,
    /// The app's spec fingerprint, or `None` when the app is gone.
    fingerprint: Option<String>,
    /// Where its replica is placed.
    placed_on: Option<NodeId>,
    /// Whether the app is stopped.
    stopped: bool,
    /// Whether its replica runs under a writer lease (#2114).
    leased: bool,
}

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
    hashes: HashMap<MoveId, HashWatch>,
    /// When gossip first called each member dead or gone, in this node's
    /// view ([`Watch::watch_members`]).
    down_since: HashMap<NodeId, Instant>,
    /// When this node last saw each member alive or suspect.
    last_seen_up: HashMap<NodeId, Instant>,
    /// When this node first looked at a roster that listed anyone.
    watching_since: Option<Instant>,
    /// Whether gossip's roster feeds this watch ([`Watch::on_gossip`]).
    /// The leader-only model and the tests that leave it out time a node
    /// from the first move that names it.
    on_gossip: bool,
    down_after: Duration,
    /// The restores this node is activating under a writer lease's wait.
    /// Kept when this node stops leading ([`Watch::clear`]).
    fences: LeaseFences,
    /// The silence a writer lease's home must have had before such a
    /// restore activates: the lease and its margin.
    lease_bound: Duration,
}

/// One source's hashing as this leader has followed it.
#[derive(Debug, Clone, Copy)]
struct HashWatch {
    pace: PaceWatch,
    /// Whether the source has said its manifests are built.
    done: bool,
    /// When this leader saw it go from hashing to done. `None` when its
    /// first sight was of a finished hash: it can't say when that ended.
    finished_at: Option<Instant>,
}

/// How far a node says it is: an import's bytes written and entries made,
/// or a hashing's bytes read and entries described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Count {
    bytes: u64,
    entries: u64,
}

/// What a node reports of one import or one hashing: its counts, and when
/// the attempt they belong to started, by the node's clock (#3175).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reported {
    /// Bytes written or read.
    pub bytes: u64,
    /// Entries made or described.
    pub entries: u64,
    /// When the attempt started, in milliseconds since the Unix epoch.
    pub started_at_unix_ms: u64,
}

impl Reported {
    fn count(self) -> Count {
        Count {
            bytes: self.bytes,
            entries: self.entries,
        }
    }

    fn is_zero(self) -> bool {
        self.bytes == 0 && self.entries == 0
    }
}

/// One import or one hashing as this leader has followed it: the furthest
/// the node has reported, and the mark its pace is measured from (#3138).
#[derive(Debug, Clone, Copy)]
struct PaceWatch {
    /// When the attempt this watch follows started, by the node's clock.
    started_at_unix_ms: u64,
    /// The furthest count the node has reported in it.
    seen: Count,
    /// When that count last grew.
    grew_at: Instant,
    /// The count at the mark.
    mark: Count,
    /// When the mark was made.
    mark_at: Instant,
    /// When the mark last moved up because a stretch kept to the floor:
    /// this leader's latest proof that the work is on course.
    kept_pace_at: Option<Instant>,
}

/// From `then` to `now` in milliseconds.
fn ms_since(then: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(then)
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

impl PaceWatch {
    /// A watch of the attempt `reported` belongs to that starts now, at its
    /// count.
    fn starting(reported: Reported, now: Instant) -> Self {
        let count = reported.count();
        Self {
            started_at_unix_ms: reported.started_at_unix_ms,
            seen: count,
            grew_at: now,
            mark: count,
            mark_at: now,
            kept_pace_at: None,
        }
    }

    fn gained(&self) -> Count {
        Count {
            bytes: self.seen.bytes.saturating_sub(self.mark.bytes),
            entries: self.seen.entries.saturating_sub(self.mark.entries),
        }
    }

    fn over_ms(&self) -> u64 {
        ms_since(self.mark_at, self.grew_at)
    }

    /// Take in a report: whether it's further than before. A report of
    /// another attempt starts the watch again at its count, which is growth
    /// if the attempt has done anything (#3175): a node that started again
    /// counts from zero, and that's a new start, not a count that went
    /// back. The leader holds one attempt per node ([`take_reports`]), the
    /// latest to arrive, so "another" is enough: the starts are never
    /// ordered, and a clock that went back can't make a new attempt look
    /// old. Within one attempt, the mark moves up when the stretch that
    /// ends here kept to the floor.
    fn grew(&mut self, reported: Reported, now: Instant) -> bool {
        if reported.started_at_unix_ms != self.started_at_unix_ms {
            *self = Self::starting(reported, now);
            return !reported.is_zero();
        }
        let count = reported.count();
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
            self.kept_pace_at = Some(now);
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
            last_seen_up: HashMap::new(),
            watching_since: None,
            on_gossip: false,
            down_after,
            fences: LeaseFences::default(),
            lease_bound: crate::moves::writer_lease::SILENCE_BEFORE_FAILOVER,
        }
    }

    /// The same watch, waiting `bound` instead of the writer lease and its
    /// margin before a restore activates without its home's fence (tests).
    pub fn with_lease_bound(self, bound: Duration) -> Self {
        Self {
            lease_bound: bound,
            ..self
        }
    }

    /// Note this round's view of gossip: its whole roster, Dead and Left
    /// members included. Every node calls this every round, leader or not,
    /// so a node's down clock starts when gossip first calls it dead, not
    /// when a move first names it (#3310): the first restore from a home
    /// that died minutes ago used to wait the whole [`DOWN_AFTER`] again.
    ///
    /// A node gossip no longer lists at all (it removes down members, after
    /// its cleanup timeout or at once) counts from when this node last saw
    /// it alive or suspect; one it never saw so counts from this node's
    /// first look at a roster that listed anyone: a recovered council's
    /// lost machines. An empty roster (gossip not started yet) changes
    /// nothing.
    pub fn watch_members(&mut self, roster: &[(NodeId, NodeState)], now: Instant) {
        if roster.is_empty() {
            return;
        }
        self.watching_since.get_or_insert(now);
        for (node, state) in roster {
            if state.is_down() {
                self.down_since.entry(node.clone()).or_insert(now);
            } else {
                self.down_since.remove(node);
                self.last_seen_up.insert(node.clone(), now);
            }
        }
        let listed = |node: &NodeId| roster.iter().any(|(member, _)| member == node);
        // A node gone from the roster is timed from its last sighting below,
        // which comes no later than its death.
        self.down_since.retain(|node, _| listed(node));
        // Once a sighting is a whole delay old it can't hold a node up, and
        // the first look (earlier still) says the same: forget it.
        let down_after = self.down_after;
        self.last_seen_up
            .retain(|node, seen| listed(node) || now.saturating_duration_since(*seen) < down_after);
    }

    /// The move loop's watch, which [`Watch::watch_members`] feeds from
    /// gossip's roster every round. Until it has seen a roster it calls no
    /// node down: a Bun whose gossip stayed silent would otherwise call
    /// every node down once a move had named it for [`DOWN_AFTER`].
    pub fn on_gossip() -> Self {
        Self {
            on_gossip: true,
            ..Self::default()
        }
    }

    /// Whether `node` has been dead or gone (not in `not_dead`) for at
    /// least [`DOWN_AFTER`] in this node's view of gossip.
    pub(crate) fn down(&mut self, node: &NodeId, not_dead: &[NodeId], now: Instant) -> bool {
        if not_dead.contains(node) {
            self.down_since.remove(node);
            return false;
        }
        let since = match (self.down_since.get(node), self.watching_since) {
            (Some(since), _) => *since,
            // Gone from the roster: since this node last saw it up, or since
            // it started watching if it never did.
            (None, Some(watching)) => self
                .last_seen_up
                .get(node)
                .map_or(watching, |seen| (*seen).max(watching)),
            // No roster seen yet: gossip hasn't said anything about it.
            (None, None) if self.on_gossip => return false,
            // A model of the leader alone, with no gossip: from the first
            // time a move named it.
            (None, None) => *self.down_since.entry(node.clone()).or_insert(now),
        };
        now.saturating_duration_since(since) >= self.down_after
    }

    /// How long this leader has watched `record` in its phase, starting the
    /// clock now if it hasn't before.
    pub fn waited(&mut self, record: &MoveRecord, now: Instant) -> Duration {
        let started = *self.since.entry((record.id, record.phase)).or_insert(now);
        now.saturating_duration_since(started)
    }

    /// The import of `id` has reached `bytes` written and `entries` made:
    /// if that's further than before, its phase's clock starts again, so
    /// the stall deadline measures a stall, not the size of the volume. Its
    /// pace is measured too: from its first byte or entry (or this leader's
    /// first sight of an import already under way), and again from each
    /// stretch that kept to the floor ([`ImportPace::course`]).
    ///
    /// Nothing written or made is no import yet: the target waits for the
    /// source's manifests, and neither clock starts on that (#3138 review,
    /// F1).
    ///
    /// An import that started again counts from zero under another start:
    /// the watch follows the new attempt from its first byte or entry
    /// (#3175).
    pub fn progressed(&mut self, id: MoveId, phase: MovePhase, reported: Reported, now: Instant) {
        if reported.is_zero() {
            return;
        }
        let grew = match self.imports.get_mut(&id) {
            Some(import) => import.grew(reported, now),
            None => {
                self.imports.insert(id, PaceWatch::starting(reported, now));
                true
            }
        };
        if grew {
            self.since.insert((id, phase), now);
        }
    }

    /// The pace of `id`'s import, once the target has reported a byte or
    /// an entry of one.
    pub fn pace(&self, id: MoveId) -> Option<ImportPace> {
        self.imports.get(&id).map(|import| ImportPace {
            bytes: import.seen.bytes,
            entries: import.seen.entries,
            gained_bytes: import.gained().bytes,
            gained_entries: import.gained().entries,
            over_ms: import.over_ms(),
        })
    }

    /// The source of `id` says it has read `bytes` in `entries` entries of
    /// the move's volumes, and whether its manifests are built. Growth
    /// starts the phase's clock again, as an import's does, and the pace is
    /// measured from this leader's first sight of the hashing
    /// ([`HashingPace::course`]). The watch also keeps when a stretch last
    /// kept to the floor and when it saw the hashing end, for the planner
    /// to commit to the record ([`crate::moves::MoveChange::Alive`]). Once
    /// the copy's first byte is in, the hashing is over, and a report of it
    /// moves no clock.
    ///
    /// A hashing that started again (a failed job, a Bun restart on the
    /// source) counts from zero under another start: the watch follows it
    /// as a new attempt (#3175). One that starts again after the copy has
    /// begun means the copy will start over too (the source has nothing to
    /// serve it from until the new manifests are built), so the watch drops
    /// the copy and follows the hashing again.
    pub fn hashed(
        &mut self,
        id: MoveId,
        phase: MovePhase,
        reported: Reported,
        done: bool,
        now: Instant,
    ) {
        let fresh = |now| HashWatch {
            pace: PaceWatch::starting(reported, now),
            done,
            finished_at: None,
        };
        let grew = match self.hashes.get_mut(&id) {
            Some(hashing) if reported.started_at_unix_ms != hashing.pace.started_at_unix_ms => {
                *hashing = fresh(now);
                if self.imports.remove(&id).is_some() {
                    crate::diag!("moves: {id}'s source is hashing again; its copy will start over");
                }
                !reported.is_zero()
            }
            Some(hashing) => {
                if done && !hashing.done {
                    hashing.done = true;
                    hashing.finished_at = Some(now);
                }
                hashing.pace.grew(reported, now)
            }
            None => {
                self.hashes.insert(id, fresh(now));
                !reported.is_zero()
            }
        };
        if grew && !self.imports.contains_key(&id) {
            self.since.insert((id, phase), now);
        }
    }

    /// The pace of the hashing of `id`'s volumes at `now`, once its source
    /// has reported it.
    pub fn hashing(&self, id: MoveId, now: Instant) -> Option<HashingPace> {
        self.hashes.get(&id).map(|hashing| HashingPace {
            bytes: hashing.pace.seen.bytes,
            entries: hashing.pace.seen.entries,
            gained_bytes: hashing.pace.gained().bytes,
            gained_entries: hashing.pace.gained().entries,
            over_ms: hashing.pace.over_ms(),
            done: hashing.done,
            kept_pace_ms_ago: hashing.pace.kept_pace_at.map(|at| ms_since(at, now)),
            finished_ms_ago: hashing.finished_at.map(|at| ms_since(at, now)),
        })
    }

    /// How far the volumes of `id` have got as this leader has followed
    /// them (#3178): the copy once a byte or entry of it is in, the hashing
    /// before that, with when the counts last grew, at `now`, which is
    /// `now_unix_ms` by the wall clock. `None` before the leader has heard
    /// of either.
    pub fn transfer(&self, id: MoveId, now: Instant, now_unix_ms: u64) -> Option<Transfer> {
        let hashing_started = self
            .hashes
            .get(&id)
            .map(|hashing| hashing.pace.started_at_unix_ms);
        let (stage, pace) = match (self.imports.get(&id), self.hashes.get(&id)) {
            (Some(import), _) => (TransferStage::Copying, import),
            (None, Some(hashing)) if hashing.done => (TransferStage::Hashed, &hashing.pace),
            (None, Some(hashing)) => (TransferStage::Hashing, &hashing.pace),
            (None, None) => return None,
        };
        // The planner numbers the attempt against the record's note.
        Some(Transfer {
            stage,
            bytes: pace.seen.bytes,
            entries: pace.seen.entries,
            attempt: 1,
            started_at_unix_ms: pace.started_at_unix_ms,
            hashing_started_at_unix_ms: hashing_started,
            grew_at_unix_ms: now_unix_ms.saturating_sub(ms_since(pace.grew_at, now)),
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
            if let MoveReport::Importing {
                id,
                bytes,
                entries,
                started_at_unix_ms,
                ..
            } = report
                && let Some(record) = copying(id)
            {
                let reported = Reported {
                    bytes: *bytes,
                    entries: *entries,
                    started_at_unix_ms: *started_at_unix_ms,
                };
                self.progressed(*id, record.phase, reported, now);
            }
        }
        for report in reports {
            if let MoveReport::Hashing {
                id,
                bytes,
                entries,
                done,
                started_at_unix_ms,
                ..
            } = report
                && let Some(record) = copying(id)
            {
                let reported = Reported {
                    bytes: *bytes,
                    entries: *entries,
                    started_at_unix_ms: *started_at_unix_ms,
                };
                self.hashed(*id, record.phase, reported, *done, now);
            }
        }
    }

    /// Forget the moves' clocks: this node stopped leading. The members'
    /// clocks stay: they are this node's view of gossip, which doesn't
    /// change with the lead.
    pub fn clear(&mut self) {
        self.since.clear();
        self.imports.clear();
        self.hashes.clear();
    }

    fn retain(&mut self, live: &[Planned]) {
        self.imports
            .retain(|id, _| live.iter().any(|planned| planned.record.id == *id));
        self.hashes
            .retain(|id, _| live.iter().any(|planned| planned.record.id == *id));
        self.since.retain(|(id, phase), _| {
            live.iter()
                .any(|planned| planned.record.id == *id && planned.record.phase == *phase)
        });
    }
}

/// The restores this leader is activating without their home's fence, on
/// the operator's word that the home is off, for apps under a writer lease
/// (#2114).
///
/// A home that's cut off rather than powered off keeps its writer lease,
/// and runs the app, for up to the lease after its last renewal. So such a
/// restore activates only once the leader has granted the replica nothing
/// for the lease and its margin, counted from its last grant or this
/// leader's takeover, as a failover counts. The check and the start of
/// refusing the home's renewals are one step under the contacts lock
/// ([`WriterContacts::try_begin_failover`]); the refusals end once the
/// activation's outcome is known ([`LeaseFences::settle`]).
///
/// It outlives the lead, unlike [`Watch`]'s move clocks: a replica whose
/// renewals this node refuses keeps being refused until this node, leading
/// again, reads how its activation ended. Renewals only reach a leader, so
/// a follower's refusals turn nothing away.
#[derive(Debug, Default)]
pub struct LeaseFences {
    activating: std::collections::BTreeMap<Replica, MoveId>,
}

impl LeaseFences {
    /// How much longer `replica`'s home may hold its writer lease at
    /// `now`, by this leader's count: `bound` (the lease and its margin)
    /// less the replica's silence, or what's left of a recovered council's
    /// `hold`, whichever is longer. Zero once this leader is activating it.
    pub fn left(
        &self,
        contacts: &WriterContacts,
        replica: &Replica,
        now: Instant,
        bound: Duration,
        hold: Option<Duration>,
    ) -> Duration {
        if self.activating.contains_key(replica) {
            return Duration::ZERO;
        }
        bound
            .saturating_sub(contacts.silence(replica, now))
            .max(hold.unwrap_or_default())
    }

    /// Start activating move `id` of `replica`: if its home's lease has
    /// run out by this leader's count, refuse its renewals from here on and
    /// return `Ok`; otherwise how much longer it may run. A replica this
    /// leader is already activating (a write whose outcome it didn't learn)
    /// goes ahead again: its renewals are still refused.
    pub fn begin(
        &mut self,
        contacts: &mut WriterContacts,
        replica: &Replica,
        id: MoveId,
        now: Instant,
        bound: Duration,
        hold: Option<Duration>,
    ) -> Result<(), Duration> {
        if self.activating.contains_key(replica) {
            return Ok(());
        }
        if let Some(hold) = hold.filter(|hold| !hold.is_zero()) {
            return Err(hold);
        }
        if !contacts.try_begin_failover(replica, now, bound) {
            return Err(self
                .left(contacts, replica, now, bound, None)
                .max(Duration::from_millis(1)));
        }
        self.activating.insert(replica.clone(), id);
        Ok(())
    }

    /// The council answered the activation of `replica`'s move: applied
    /// or refused, either way known. Its renewals are answered again, from
    /// where the council now places it.
    pub fn finish(&mut self, contacts: &mut WriterContacts, replica: &Replica, now: Instant) {
        if self.activating.remove(replica).is_some() {
            contacts.finish_failover(replica, now);
        }
    }

    /// End the refusals of every replica whose move has left `StateReady`
    /// in committed state, or is gone: it activated, or it was cancelled,
    /// and either is final. One still `StateReady` stays refused, and its
    /// activation is written again.
    pub fn settle(
        &mut self,
        contacts: &mut WriterContacts,
        phases: &std::collections::BTreeMap<MoveId, MovePhase>,
        now: Instant,
    ) {
        let settled: Vec<Replica> = self
            .activating
            .iter()
            .filter(|(_, id)| phases.get(id) != Some(&MovePhase::StateReady))
            .map(|(replica, _)| replica.clone())
            .collect();
        for replica in settled {
            self.finish(contacts, &replica, now);
        }
    }

    /// Whether this leader is activating `replica`'s restore.
    pub fn activating(&self, replica: &Replica) -> bool {
        self.activating.contains_key(replica)
    }
}

/// The leader's loop. Every node runs it; followers only wait.
///
/// `roster_rx` is gossip's whole roster, Dead and Left members included
/// (`MembershipTable::roster`), not the live-only membership watch: the
/// down clock needs to see a member go Dead to time it from then (#3310).
pub async fn run_move_leader(
    council: Arc<CouncilNode>,
    roster_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    shutdown: CancellationToken,
) {
    let mut interval = tokio::time::interval(ROUND_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut clocks = Watch::on_gossip();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        // Copy what's needed out of the borrow in one statement.
        let roster: Vec<(NodeId, NodeState)> = roster_rx
            .borrow()
            .iter()
            .map(|member| (member.node_id.clone(), member.state))
            .collect();
        // Suspect isn't dead: only Dead and Left (or gone from the roster)
        // count.
        let not_dead: Vec<NodeId> = roster
            .iter()
            .filter(|(_, state)| !state.is_down())
            .map(|(node, _)| node.clone())
            .collect();
        clocks.watch_members(&roster, Instant::now());
        leader_round(&council, &not_dead, &mut clocks).await;
    }
}

/// Add what a node just reported to the leader's `reports` (#3175). A
/// node's `Importing` or `Hashing` from another attempt than the one the
/// leader holds replaces it: the node posts its reports in order, so the
/// latest to arrive is its current attempt, whatever the two starts say. A
/// node whose clock went back across a restart starts its new attempt
/// "earlier" than the old one, and ordering by the starts would keep the
/// dead attempt for ever.
pub fn take_reports(reports: &mut BTreeSet<MoveReport>, incoming: Vec<MoveReport>) {
    // (kind, move, node) and the start of the attempt a report belongs to.
    fn attempt(report: &MoveReport) -> Option<((bool, MoveId, &NodeId), u64)> {
        match report {
            MoveReport::Importing {
                id,
                node,
                started_at_unix_ms,
                ..
            } => Some(((true, *id, node), *started_at_unix_ms)),
            MoveReport::Hashing {
                id,
                node,
                started_at_unix_ms,
                ..
            } => Some(((false, *id, node), *started_at_unix_ms)),
            _ => None,
        }
    }
    for report in incoming {
        if let Some((key, started)) = attempt(&report) {
            reports.retain(|held| {
                attempt(held).is_none_or(|(held_key, held_started)| {
                    held_key != key || held_started == started
                })
            });
        }
        reports.insert(report);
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
    // [`take_reports`] has already dropped an attempt a node started over,
    // so these are counts of one attempt.
    let mut furthest: HashMap<MoveId, (u64, u64)> = HashMap::new();
    let mut furthest_hashed: HashMap<MoveId, (bool, u64, u64)> = HashMap::new();
    for report in reports.iter() {
        match report {
            MoveReport::Importing {
                id, bytes, entries, ..
            } => {
                let key = (*bytes, *entries);
                let best = furthest.entry(*id).or_insert(key);
                *best = (*best).max(key);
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
        MoveReport::Importing {
            id, bytes, entries, ..
        } => furthest.get(id) == Some(&(*bytes, *entries)),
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
        // Only a restore's target unpacks an archive.
        MoveReport::RestoreFailed {
            node, code, reason, ..
        } => {
            record.is_restore()
                && *node == record.target
                && crate::moves::restore::known_code(code)
                && reason.len() <= MAX_REFUSAL_BYTES
        }
        MoveReport::Switched { node, .. } => record.is_restore() && *node == record.target,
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
    let (live, cordoned, retired, phases, recovered) = council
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
                    let spec = desired.apps.get(&record.replica.app);
                    let placed_on = desired
                        .scheduling
                        .get(&record.replica.app)
                        .and_then(|placements| {
                            placements
                                .iter()
                                .find(|placement| placement.ordinal == record.replica.ordinal)
                        })
                        .map(|placement| placement.node_id.clone());
                    Planned {
                        record: record.clone(),
                        fingerprint: spec.map(crate::meat::deploy_types::rollout_fingerprint),
                        placed_on,
                        stopped: desired.stopped_apps.contains(&record.replica.app),
                        leased: spec.is_some_and(crate::moves::writer_lease::standby_protected),
                    }
                })
                .collect();
            let involved: BTreeSet<String> = live
                .iter()
                .flat_map(|planned| {
                    [
                        planned.record.source.0.clone(),
                        planned.record.target.0.clone(),
                    ]
                })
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
            let phases: std::collections::BTreeMap<MoveId, MovePhase> = desired
                .moves
                .records
                .iter()
                .map(|(id, record)| (*id, record.phase))
                .collect();
            (live, cordoned, retired, phases, desired.recovered_council)
        })
        .await;
    let records: Vec<MoveRecord> = live.iter().map(|planned| planned.record.clone()).collect();
    clocks.retain(&live);
    let now = Instant::now();
    let mut health_of = std::collections::BTreeMap::new();
    for planned in &live {
        let record = &planned.record;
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
    let unix_now = now_unix_ms();
    // What's left of each leased replica's writer lease, read once under
    // the contacts lock, after ending the refusals of activations the
    // council has since settled.
    let leases_left: std::collections::BTreeMap<MoveId, u64> = {
        let mut contacts = council.writer_contacts().lock().await;
        contacts.observe_term(council.current_term(), now);
        clocks.fences.settle(&mut contacts, &phases, now);
        let hold = contacts.recovery_hold(recovered.as_ref(), now);
        live.iter()
            .filter(|planned| planned.leased)
            .map(|planned| {
                let left = clocks.fences.left(
                    &contacts,
                    &planned.record.replica,
                    now,
                    clocks.lease_bound,
                    hold,
                );
                (
                    planned.record.id,
                    u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
                )
            })
            .collect()
    };
    let (changes, fenced_activations): (Vec<_>, BTreeSet<MoveId>) = {
        let mut reports = council.move_reports().lock().await;
        prune_reports(&mut reports, &records);
        clocks.observe_reports(&records, &reports, now);
        let fenced_activations = live
            .iter()
            .filter(|planned| planned.leased && plan::skips_home_fence(&planned.record, &reports))
            .map(|planned| planned.record.id)
            .collect();
        let changes = live
            .iter()
            .filter_map(|planned| {
                let record = &planned.record;
                let waited_ms = clocks
                    .waited(record, now)
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX);
                plan::next(
                    record,
                    plan::Context {
                        reports: &reports,
                        spec_fingerprint: planned.fingerprint.as_deref(),
                        placed_on: planned.placed_on.as_ref(),
                        source: health(&record.source),
                        target: health(&record.target),
                        waited_ms,
                        now_unix_ms: unix_now,
                        import: clocks.pace(record.id),
                        hashing: clocks.hashing(record.id, now),
                        app_stopped: planned.stopped,
                        transfer: clocks.transfer(record.id, now, unix_now),
                        writer_lease_left_ms: leases_left.get(&record.id).copied(),
                    },
                )
            })
            .collect();
        (changes, fenced_activations)
    };
    for change in changes {
        let described = describe(&change);
        // An activation that skips a leased home's fence waits for its
        // lease, and refuses its renewals from the check until the outcome
        // is known (#2114).
        let fenced = match &change {
            crate::moves::MoveChange::Advance {
                id,
                to: MovePhase::ActivationAuthorised,
                ..
            } if fenced_activations.contains(id) => records
                .iter()
                .find(|record| record.id == *id)
                .map(|record| record.replica.clone()),
            _ => None,
        };
        if let Some(replica) = &fenced
            && let Err(left) =
                begin_fenced_activation(council, clocks, &change, replica, recovered.as_ref()).await
        {
            crate::diag!(
                "moves: {described} waits {}s more for the home's writer lease on {replica} to \
                 run out",
                left.as_secs().max(1)
            );
            continue;
        }
        let written = council
            .write_within(Duration::from_secs(3), RaftRequest::Move(Box::new(change)))
            .await;
        if let Some(replica) = &fenced
            && written.is_ok()
        {
            let mut contacts = council.writer_contacts().lock().await;
            clocks.fences.finish(&mut contacts, replica, Instant::now());
        }
        match written {
            Ok(CouncilResponse::Refused { reason }) => {
                crate::diag!("moves: refused {described}: {reason}");
            }
            Ok(_) => crate::diag!("moves: {described}"),
            Err(error) => {
                // An activation whose outcome isn't known keeps refusing
                // the home's renewals until a later round reads it.
                crate::diag!("moves: could not write {described}: {error}");
                return;
            }
        }
    }
}

/// Check, under the contacts lock, that the home's writer lease on
/// `replica` has run out by this leader's count, and start refusing its
/// renewals; otherwise how much longer it may run.
async fn begin_fenced_activation(
    council: &CouncilNode,
    clocks: &mut Watch,
    change: &crate::moves::MoveChange,
    replica: &Replica,
    recovered: Option<&crate::moves::writer_lease::RecoveredCouncil>,
) -> Result<(), Duration> {
    let crate::moves::MoveChange::Advance { id, .. } = change else {
        return Ok(());
    };
    let now = Instant::now();
    let mut contacts = council.writer_contacts().lock().await;
    contacts.observe_term(council.current_term(), now);
    let hold = contacts.recovery_hold(recovered, now);
    clocks
        .fences
        .begin(&mut contacts, replica, *id, now, clocks.lease_bound, hold)
}

fn describe(change: &crate::moves::MoveChange) -> String {
    use crate::moves::MoveChange;
    match change {
        MoveChange::Request {
            replica, target, ..
        } => format!("move {replica} to {target}"),
        MoveChange::Advance { id, to, .. } => format!("{id} is {to}"),
        MoveChange::Progress {
            id, bytes, entries, ..
        } => format!("{id} imported {bytes} bytes and {entries} entries so far"),
        MoveChange::Alive { id, .. } => {
            format!("{id} is alive: its source's hashing kept to the floor, or has ended")
        }
        MoveChange::Counted { id, transfer, .. } => format!(
            "{id}: {:?}, {} bytes and {} entries",
            transfer.stage, transfer.bytes, transfer.entries
        ),
        MoveChange::WriterLeaseWait {
            id, until_unix_ms, ..
        } => format!(
            "{id} waits, before it activates, for its home's writer lease to run out (at \
             {until_unix_ms} ms)"
        ),
        MoveChange::Cancel { id, reason, .. } => format!("{id} cancelled: {reason}"),
        MoveChange::RestoreFailed {
            id, code, reason, ..
        } => format!("{id} cancelled, its archive failed ({code}): {reason}"),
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

    fn db() -> Replica {
        Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        }
    }

    const BOUND: Duration = crate::moves::writer_lease::SILENCE_BEFORE_FAILOVER;

    /// #2114: a restore that skips its home's fence activates only once
    /// the home has gone the lease and its margin without a grant, counted
    /// from its last one, and from the check on every renewal is refused,
    /// as a failover's are, until the activation's outcome is known.
    #[test]
    fn a_fenced_activation_waits_out_the_lease_and_its_margin_and_then_refuses_renewals() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        assert!(contacts.record(&db(), start), "the home's last renewal");
        let mut fences = LeaseFences::default();
        let ten = start + Duration::from_secs(10);
        assert_eq!(
            fences.left(&contacts, &db(), ten, BOUND, None),
            BOUND - Duration::from_secs(10)
        );
        assert_eq!(
            fences.begin(&mut contacts, &db(), MoveId(1), ten, BOUND, None),
            Err(BOUND - Duration::from_secs(10))
        );
        assert!(
            !contacts.failing_over(&db()),
            "a refused start refuses nothing"
        );
        let done = start + BOUND;
        assert_eq!(
            fences.left(&contacts, &db(), done, BOUND, None),
            Duration::ZERO
        );
        assert_eq!(
            fences.begin(&mut contacts, &db(), MoveId(1), done, BOUND, None),
            Ok(())
        );
        assert!(contacts.failing_over(&db()));
        assert!(
            !contacts.record(&db(), done),
            "the home's renewal is refused while the activation commits"
        );
        assert!(fences.activating(&db()));
        assert_eq!(
            fences.begin(&mut contacts, &db(), MoveId(1), done, BOUND, None),
            Ok(()),
            "an activation whose write was lost is written again"
        );
        fences.finish(&mut contacts, &db(), done);
        assert!(!contacts.failing_over(&db()));
        assert!(!fences.activating(&db()));
    }

    /// A leader that took over has granted nothing, so it counts the
    /// home's silence from its takeover: never sooner than a leader with
    /// full memory would.
    #[test]
    fn a_new_leader_counts_the_homes_silence_from_its_takeover() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        contacts.record(&db(), start);
        let takeover = start + Duration::from_secs(70);
        contacts.observe_term(4, takeover);
        let fences = LeaseFences::default();
        assert_eq!(
            fences.left(
                &contacts,
                &db(),
                takeover + Duration::from_secs(30),
                BOUND,
                None
            ),
            BOUND - Duration::from_secs(30)
        );
    }

    /// A recovered council can't know what the lost one granted, so its
    /// hold counts too (#3285).
    #[test]
    fn a_recovered_councils_hold_delays_a_fenced_activation() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        let mut fences = LeaseFences::default();
        let silent = start + BOUND;
        let hold = Some(Duration::from_secs(25));
        assert_eq!(
            fences.left(&contacts, &db(), silent, BOUND, hold),
            Duration::from_secs(25)
        );
        assert_eq!(
            fences.begin(&mut contacts, &db(), MoveId(1), silent, BOUND, hold),
            Err(Duration::from_secs(25))
        );
        assert!(!contacts.failing_over(&db()));
    }

    /// The refusals end once committed state says how the activation
    /// ended: it activated, or the restore was cancelled or forgotten. A
    /// restore still `StateReady` (its write was lost) keeps them.
    #[test]
    fn a_fenced_activation_is_settled_from_committed_state() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        let mut fences = LeaseFences::default();
        // Each finish counts as a grant, so each round starts a bound later.
        let mut silent = start;
        for (phase, settled) in [
            (Some(MovePhase::StateReady), false),
            (Some(MovePhase::ActivationAuthorised), true),
            (Some(MovePhase::Cancelled), true),
            (None, true),
        ] {
            silent += BOUND;
            fences
                .begin(&mut contacts, &db(), MoveId(1), silent, BOUND, None)
                .unwrap();
            let phases = phase.map(|phase| (MoveId(1), phase)).into_iter().collect();
            fences.settle(&mut contacts, &phases, silent);
            assert_eq!(!contacts.failing_over(&db()), settled, "{phase:?}");
            assert_eq!(!fences.activating(&db()), settled, "{phase:?}");
            fences.finish(&mut contacts, &db(), silent);
        }
    }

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
            imported_entries: 0,
            transfer: None,
            sized_volumes: false,
            reason: None,
            stopped_in: None,
            restore: None,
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

    fn roster(members: &[(&str, NodeState)]) -> Vec<(NodeId, NodeState)> {
        members
            .iter()
            .map(|(name, state)| (NodeId((*name).into()), *state))
            .collect()
    }

    /// The node itself is always in gossip's roster.
    fn with_self(members: &[(&str, NodeState)]) -> Vec<(NodeId, NodeState)> {
        let mut all = roster(&[("self", NodeState::Alive)]);
        all.extend(roster(members));
        all
    }

    /// #3310: the down clock starts when gossip calls the node dead, not
    /// when a move first names it. A restore from a home that died long
    /// ago used to wait the whole delay.
    #[test]
    fn a_node_gossip_called_dead_before_any_move_named_it_is_down_on_time() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let b = NodeId("b".into());
        clocks.watch_members(&with_self(&[("b", NodeState::Alive)]), start);
        let died = start + Duration::from_secs(40);
        clocks.watch_members(&with_self(&[("b", NodeState::Dead)]), died);
        clocks.watch_members(&with_self(&[("b", NodeState::Dead)]), died + DOWN_AFTER / 2);
        // A move names b only now: b has been dead for the whole delay.
        assert!(!clocks.down(&b, &[], died + DOWN_AFTER - Duration::from_secs(1)));
        assert!(clocks.down(&b, &[], died + DOWN_AFTER));
    }

    /// #3311 review: a single Dead verdict on a node this Bun saw alive a
    /// moment ago is not a node dead for the whole delay, however long the
    /// Bun has run, even once gossip drops it from the roster (it removes
    /// down members, sometimes at once).
    #[test]
    fn a_node_seen_alive_and_then_gone_from_the_roster_is_timed_from_its_last_sighting() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let b = NodeId("b".into());
        let alive = with_self(&[("b", NodeState::Alive)]);
        clocks.watch_members(&alive, start);
        let last_seen = start + Duration::from_secs(60);
        clocks.watch_members(&alive, last_seen);
        // Gone from the roster altogether, as a reaped member is.
        let reaped = last_seen + Duration::from_secs(1);
        clocks.watch_members(&with_self(&[]), reaped);
        assert!(!clocks.down(&b, &[], reaped + Duration::from_secs(5)));
        assert!(!clocks.down(&b, &[], last_seen + DOWN_AFTER - Duration::from_secs(1)));
        assert!(clocks.down(&b, &[], last_seen + DOWN_AFTER));
    }

    /// A node this Bun never saw alive (a recovered council's lost machines)
    /// has been gone for as long as this Bun has watched gossip.
    #[test]
    fn a_node_never_seen_alive_is_down_once_this_node_has_watched_for_the_delay() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let gone = NodeId("gone".into());
        clocks.watch_members(&with_self(&[]), start);
        assert!(
            !clocks.down(&gone, &[], start + DOWN_AFTER / 2),
            "only just watching"
        );
        assert!(clocks.down(&gone, &[], start + DOWN_AFTER));
    }

    /// #3311 re-check: the move loop's watch calls nobody down before it
    /// has seen a roster, however long that takes and however often a move
    /// names a node: otherwise a Bun whose gossip stayed silent for 30 s
    /// would call every node down.
    #[test]
    fn a_watch_on_gossip_with_no_roster_yet_never_calls_a_node_down() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let b = NodeId("b".into());
        assert!(!clocks.down(&b, &[], start));
        clocks.watch_members(&[], start + DOWN_AFTER);
        assert!(!clocks.down(&b, &[], start + DOWN_AFTER * 2));
        assert!(!clocks.down(&b, &[], start + DOWN_AFTER * 10));
        // Once it has a roster, the node counts from then.
        let first = start + DOWN_AFTER * 10;
        clocks.watch_members(&with_self(&[]), first);
        assert!(!clocks.down(&b, &[], first + DOWN_AFTER / 2));
        assert!(clocks.down(&b, &[], first + DOWN_AFTER));
    }

    /// Gossip's roster is empty until it starts: watching starts with the
    /// first roster that lists anyone.
    #[test]
    fn watching_starts_at_the_first_roster_that_lists_anyone() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let gone = NodeId("gone".into());
        clocks.watch_members(&[], start);
        let first = start + Duration::from_secs(20);
        clocks.watch_members(&with_self(&[]), first);
        assert!(!clocks.down(&gone, &[], start + DOWN_AFTER));
        assert!(clocks.down(&gone, &[], first + DOWN_AFTER));
    }

    /// A briefly empty roster forgets nobody.
    #[test]
    fn an_empty_roster_forgets_no_sighting() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let b = NodeId("b".into());
        clocks.watch_members(&with_self(&[("b", NodeState::Alive)]), start);
        let last_seen = start + Duration::from_secs(60);
        clocks.watch_members(&with_self(&[("b", NodeState::Alive)]), last_seen);
        clocks.watch_members(&[], last_seen + Duration::from_secs(1));
        assert!(!clocks.down(&b, &[], last_seen + DOWN_AFTER - Duration::from_secs(1)));
    }

    /// The membership clocks are this node's view of gossip, not its
    /// leadership: they survive a step down and come back with the lead.
    #[test]
    fn stepping_down_keeps_the_membership_clocks() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let b = NodeId("b".into());
        clocks.watch_members(&with_self(&[("b", NodeState::Dead)]), start);
        clocks.clear();
        assert!(clocks.down(&b, &[], start + DOWN_AFTER));
    }

    /// A node that came back and died again is timed from its second death.
    #[test]
    fn a_node_that_comes_back_is_timed_again_from_its_next_death() {
        let mut clocks = Watch::on_gossip();
        let start = Instant::now();
        let b = NodeId("b".into());
        clocks.watch_members(&with_self(&[("b", NodeState::Dead)]), start);
        clocks.watch_members(
            &with_self(&[("b", NodeState::Suspect)]),
            start + Duration::from_secs(10),
        );
        let again = start + Duration::from_secs(20);
        clocks.watch_members(&with_self(&[("b", NodeState::Left)]), again);
        assert!(!clocks.down(&b, &[], again + DOWN_AFTER - Duration::from_secs(1)));
        assert!(clocks.down(&b, &[], again + DOWN_AFTER));
    }

    #[test]
    fn an_import_that_progresses_keeps_its_deadline_away() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let mut moving = record(1);
        moving.phase = MovePhase::SourceFenced;
        clocks.waited(&moving, start);
        let later = start + Duration::from_secs(300);
        clocks.progressed(
            MoveId(1),
            MovePhase::SourceFenced,
            counts(1 << 30, 0),
            later,
        );
        assert_eq!(
            clocks.waited(&moving, later),
            Duration::ZERO,
            "progress restarts it"
        );
        let stalled = later + Duration::from_secs(60);
        clocks.progressed(
            MoveId(1),
            MovePhase::SourceFenced,
            counts(1 << 30, 0),
            stalled,
        );
        assert_eq!(
            clocks.waited(&moving, stalled),
            Duration::from_secs(60),
            "the same progress doesn't"
        );
    }

    /// Counts of an import or a hashing in its first attempt.
    fn counts(bytes: u64, entries: u64) -> Reported {
        Reported {
            bytes,
            entries,
            started_at_unix_ms: 1,
        }
    }

    fn importing_record() -> MoveRecord {
        let mut moving = record(1);
        moving.phase = MovePhase::SourceFenced;
        moving.carries_volumes = true;
        moving.volumes = vec!["/data".into()];
        moving
    }

    fn importing(bytes: u64) -> BTreeSet<MoveReport> {
        importing_counts(bytes, 0)
    }

    fn importing_counts(bytes: u64, entries: u64) -> BTreeSet<MoveReport> {
        BTreeSet::from([MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes,
            entries,
            started_at_unix_ms: 1,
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
        // These tests are about the pace. The note for people has its own
        // tests; here it's taken as already committed, as it is a round
        // after the leader sees the transfer, so it never shows up as a
        // change and `Progress` has the note it needs.
        let seen = clocks
            .transfer(moving.id, now, unix_ms)
            .map(|seen| seen.numbered_after(moving.transfer.as_ref()));
        let mut noted = moving.clone();
        if let Some(seen) = seen {
            if moving.transfer.is_some_and(|old| {
                old.stage == crate::moves::TransferStage::Copying && old.restarted_by(&seen)
            }) {
                noted.imported_bytes = 0;
                noted.imported_entries = 0;
            }
            noted.transfer = Some(seen);
        }
        plan::next(
            &noted,
            plan::Context {
                reports,
                spec_fingerprint: Some("v1"),
                placed_on: Some(&*A),
                source: NodeHealth::Up,
                target: NodeHealth::Up,
                waited_ms,
                now_unix_ms: unix_ms,
                import: clocks.pace(moving.id),
                hashing: clocks.hashing(moving.id, now),
                app_stopped: false,
                transfer: seen,
                writer_lease_left_ms: None,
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
                started_at_unix_ms: 1,
            },
            MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes: 0,
                entries: 0,
                started_at_unix_ms: 1,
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
            match round_with(&mut clocks, &moving, &reports, now, 1 + minute * 60_000) {
                None => {}
                // A stretch that kept pace, and the end of the hashing.
                Some(crate::moves::MoveChange::Alive { at_unix_ms, .. }) => {
                    moving.changed_at_unix_ms = at_unix_ms;
                }
                Some(other) => panic!("minute {minute} of the hashing: {other:?}"),
            }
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
                entries: 0,
                started_at_unix_ms: 1,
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
        clocks.progressed(MoveId(1), MovePhase::SourceFenced, counts(0, 0), start);
        assert_eq!(clocks.pace(MoveId(1)), None, "nothing to measure yet");
        let first = start + MINUTE * 17;
        clocks.progressed(
            MoveId(1),
            MovePhase::SourceFenced,
            counts(1 << 20, 0),
            first,
        );
        assert_eq!(
            clocks.pace(MoveId(1)),
            Some(ImportPace {
                bytes: 1 << 20,
                entries: 0,
                gained_bytes: 0,
                gained_entries: 0,
                over_ms: 0
            })
        );
        // A slow but working link, 100 KiB a second, a minute later: six
        // megabytes since first sight would be far under the floor.
        let later = first + MINUTE;
        clocks.progressed(
            MoveId(1),
            MovePhase::SourceFenced,
            counts((1 << 20) + 60 * 100 * 1024, 0),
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
                entries: 0,
                started_at_unix_ms: 1,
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
            counts(40 << 30, 900),
            false,
            later,
        );
        assert_eq!(
            clocks.hashing(MoveId(1), later),
            Some(HashingPace {
                bytes: 40 << 30,
                entries: 900,
                gained_bytes: 0,
                gained_entries: 0,
                over_ms: 0,
                done: false,
                kept_pace_ms_ago: None,
                finished_ms_ago: None,
            })
        );
        assert_eq!(
            clocks.waited(&moving, later),
            Duration::ZERO,
            "hashing under way is progress"
        );
        clocks.clear();
        assert_eq!(clocks.hashing(MoveId(1), later), None);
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
            assert_eq!(clocks.hashing(MoveId(1), later), None, "{phase}");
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
            entries: 0,
            started_at_unix_ms: 1,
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
            started_at_unix_ms: 1,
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

    /// A fenced move as one leader after another follows it, with the
    /// council's record: every change the planner returns is applied as the
    /// council would apply it, and the wall clock runs with the leader's.
    struct Followed {
        clocks: Watch,
        moving: MoveRecord,
        start: Instant,
        /// The second each `Alive` was committed in, and what it carried.
        alive: Vec<(u64, u64)>,
        /// The second each `Progress` was committed in.
        progress: Vec<u64>,
        /// The second the leader cancelled the move in, and why.
        cancelled: Option<(u64, String)>,
    }

    impl Followed {
        fn new() -> Self {
            Self {
                clocks: Watch::default(),
                moving: importing_record(),
                start: Instant::now(),
                alive: Vec::new(),
                progress: Vec::new(),
                cancelled: None,
            }
        }

        /// The wall clock `secs` after the fence (the record's
        /// `changed_at` starts at 1).
        fn unix_ms(secs: u64) -> u64 {
            1 + secs * 1000
        }

        /// One leader round `secs` after the fence.
        fn round(&mut self, secs: u64, reports: &BTreeSet<MoveReport>) {
            use crate::moves::MoveChange;
            if self.cancelled.is_some() {
                return;
            }
            let now = self.start + Duration::from_secs(secs);
            let change = round_with(
                &mut self.clocks,
                &self.moving,
                reports,
                now,
                Self::unix_ms(secs),
            );
            let Some(change) = change else { return };
            match &change {
                MoveChange::Alive { at_unix_ms, .. } => self.alive.push((secs, *at_unix_ms)),
                MoveChange::Progress { .. } => self.progress.push(secs),
                MoveChange::Cancel { reason, .. } => {
                    self.cancelled = Some((secs, reason.clone()));
                    return;
                }
                other => panic!("second {secs}: {other:?}"),
            }
            // Only a request reads its admission.
            let unread = crate::moves::Admission {
                placed_on: None,
                spec_fingerprint: None,
                managed_volumes: false,
                volume_sharers: false,
                volumes: Vec::new(),
                sized_volumes: false,
                host_paths: false,
                daemon_set: false,
                target_retired: false,
                target_cordoned: false,
                rollout_in_flight: false,
                max_unavailable: 1,
                others_unavailable: 0,
                step_held: false,
                replicas: Some(1),
                stopped: false,
            };
            let mut moves = crate::moves::Moves::default();
            moves.records.insert(self.moving.id, self.moving.clone());
            assert_eq!(
                moves.apply(&change, &unread),
                Ok(crate::moves::Applied::Recorded(self.moving.id)),
                "second {secs}: the planner asked for a change that changes nothing: {change:?}"
            );
            self.moving = moves.records[&self.moving.id].clone();
        }

        /// How long ago the record last changed, `secs` after the fence.
        fn record_age_ms(&self, secs: u64) -> u64 {
            Self::unix_ms(secs) - self.moving.changed_at_unix_ms
        }

        /// Another node takes the lead: it has measured nothing.
        fn new_leader(&mut self) {
            self.clocks.clear();
        }
    }

    /// A healthy disk hashing: nine gibibytes and a hundred entries a
    /// minute.
    fn healthy_hash(minute: u64, done: bool) -> BTreeSet<MoveReport> {
        hashing(minute * (9 << 30), minute * 100, done)
    }

    /// #3138, the collision with the record-clock cap (#3099): nothing was
    /// committed while the source hashed, so the record's `changed_at`
    /// stayed at the fence and the cap cancelled any hash longer than 30
    /// minutes, whatever its pace. The leader now commits `Alive` each time
    /// a stretch it measured kept to the floor.
    #[test]
    fn a_hash_that_keeps_pace_for_45_minutes_never_trips_the_records_cap() {
        let mut followed = Followed::new();
        followed.round(0, &importing(0));
        for minute in 1..=45u64 {
            followed.round(minute * 60, &healthy_hash(minute, false));
            assert_eq!(followed.cancelled, None, "minute {minute}");
            assert!(
                followed.record_age_ms(minute * 60)
                    <= plan::IMPORT_WINDOW_MS + plan::PROGRESS_COMMIT_MS,
                "minute {minute}: the record last changed {} ms ago",
                followed.record_age_ms(minute * 60)
            );
        }
        // First seen at minute 1, so a whole window is up at minute 11, and
        // each `Alive` carries the moment the stretch was measured.
        let marks: Vec<(u64, u64)> = [11, 21, 31, 41]
            .into_iter()
            .map(|minute| (minute * 60, Followed::unix_ms(minute * 60)))
            .collect();
        assert_eq!(followed.alive, marks);
        assert_eq!(followed.moving.imported_bytes, 0, "no byte was copied");
        assert_eq!(followed.progress, Vec::<u64>::new());
    }

    /// The other half of the collision: the copy's first `Progress` must
    /// carry the floor's share since the record last changed. Measured from
    /// the fence, a copy that began after a 40-minute hash owed 40 minutes
    /// of bytes before it could move the clock at all. The leader commits
    /// one `Alive` when it sees the hashing end, so the copy owes only
    /// what it could have written.
    #[test]
    fn a_copy_after_a_40_minute_hash_gets_its_first_progress_on_time() {
        let mut followed = Followed::new();
        followed.round(0, &importing(0));
        for minute in 1..=40u64 {
            followed.round(minute * 60, &healthy_hash(minute, minute == 40));
        }
        assert_eq!(followed.cancelled, None);
        assert_eq!(
            followed.alive.last(),
            Some(&(40 * 60, Followed::unix_ms(40 * 60))),
            "the end of the hashing is committed: {:?}",
            followed.alive
        );
        // A slow link that works: 100 KiB a second, from minute 41.
        for minute in 41..=90u64 {
            let mut reports = healthy_hash(40, true);
            reports.insert(MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes: (minute - 40) * 60 * 100 * 1024,
                entries: 0,
                started_at_unix_ms: 1,
            });
            followed.round(minute * 60, &reports);
            assert_eq!(followed.cancelled, None, "minute {minute}");
        }
        assert_eq!(
            followed.progress.first(),
            Some(&(45 * 60)),
            "five minutes after the hash ended: {:?}",
            followed.progress
        );
        assert!(followed.moving.imported_bytes > 200 << 20);
    }

    /// A stable leader still cancels a hash that stops, ten minutes after
    /// its last growth and with the hashing's reason, however many times
    /// it was committed alive before.
    #[test]
    fn a_hash_that_kept_pace_and_then_stops_is_still_cancelled_as_a_stall() {
        let mut followed = Followed::new();
        followed.round(0, &importing(0));
        for minute in 1..=15u64 {
            followed.round(minute * 60, &healthy_hash(minute, false));
        }
        assert_eq!(followed.alive.len(), 1, "{:?}", followed.alive);
        for second in (15 * 60 + 1)..=(26 * 60) {
            followed.round(second, &healthy_hash(15, false));
        }
        let (second, reason) = followed.cancelled.clone().expect("a stall must cancel");
        assert_eq!(second, 25 * 60 + 1, "ten minutes after the last growth");
        assert_eq!(
            reason,
            "source a was still hashing default/web-0's volumes and hashed nothing more for 10 \
             minutes (135.0 GiB and 1500 entries so far); the copy to b hadn't started"
        );
        assert_eq!(followed.alive.len(), 1, "a stall is never committed alive");
    }

    /// The cap's own case (#3099): the leader changes every nine minutes,
    /// so no leader's `waited` reaches the deadline, and none measures a
    /// whole window. None of them commits `Alive`, whether the source
    /// hashes or has stopped, and the record's clock ends the move thirty
    /// minutes after the fence.
    #[test]
    fn leaders_that_never_measure_a_whole_window_commit_nothing_and_the_cap_ends_the_move() {
        for stalled in [false, true] {
            let mut followed = Followed::new();
            followed.round(0, &importing(0));
            for minute in 1..=60u64 {
                if minute % 9 == 0 {
                    followed.new_leader();
                }
                let counted = if stalled { 1 } else { minute };
                followed.round(minute * 60, &healthy_hash(counted, false));
            }
            assert_eq!(followed.alive, Vec::new(), "stalled: {stalled}");
            assert_eq!(
                followed.cancelled,
                Some((
                    31 * 60,
                    "it stayed source-fenced within 10 minutes".to_string()
                )),
                "stalled: {stalled}"
            );
        }
    }

    /// The end of the hashing is committed once: not on every round while
    /// the target has yet to write its first byte, and not again by a new
    /// leader, whose first sight of the hashing is of one already done. So
    /// a copy that never starts is still ended, by the stall deadline under
    /// one leader and by the record's cap under many.
    #[test]
    fn the_end_of_the_hashing_is_committed_once_and_a_copy_that_never_starts_still_ends() {
        let hashed_for_14_minutes = || {
            let mut followed = Followed::new();
            followed.round(0, &importing(0));
            for minute in 1..=14u64 {
                followed.round(minute * 60, &healthy_hash(minute, minute == 14));
            }
            assert_eq!(
                followed.alive,
                vec![
                    (11 * 60, Followed::unix_ms(11 * 60)),
                    (14 * 60, Followed::unix_ms(14 * 60))
                ]
            );
            followed
        };
        // One leader, a round a second: nothing more, then the stall.
        let mut followed = hashed_for_14_minutes();
        for second in (14 * 60 + 1)..=(25 * 60) {
            followed.round(second, &healthy_hash(14, true));
        }
        assert_eq!(followed.alive.len(), 2, "{:?}", followed.alive);
        assert_eq!(
            followed.cancelled,
            Some((
                24 * 60 + 1,
                "it stayed source-fenced within 10 minutes".to_string()
            ))
        );
        // A new leader every nine minutes: none commits it again, and the
        // cap runs from the end of the hashing.
        let mut followed = hashed_for_14_minutes();
        for minute in 15..=60u64 {
            if minute % 9 == 0 {
                followed.new_leader();
            }
            followed.round(minute * 60, &healthy_hash(14, true));
        }
        assert_eq!(followed.alive.len(), 2, "{:?}", followed.alive);
        assert_eq!(
            followed.cancelled,
            Some((
                45 * 60,
                "it stayed source-fenced within 10 minutes".to_string()
            ))
        );
    }

    /// A hash under the floor never moves the record's clock: `Alive` is
    /// committed only for a stretch that kept to the floor, as `Progress`
    /// is. A hash that kept pace and then trickles gets no second one.
    #[test]
    fn a_trickling_hash_is_never_committed_alive() {
        let mut followed = Followed::new();
        for step in 0..=10u64 {
            followed.round(step * 300, &hashing(7 * (step + 1), 1, false));
        }
        assert_eq!(followed.alive, Vec::new());
        assert_eq!(followed.moving.changed_at_unix_ms, 1);
        assert!(
            matches!(&followed.cancelled, Some((600, reason)) if reason.contains("under the floor")),
            "{:?}",
            followed.cancelled
        );

        let mut followed = Followed::new();
        followed.round(0, &importing(0));
        for minute in 1..=11u64 {
            followed.round(minute * 60, &healthy_hash(minute, false));
        }
        for step in 1..=10u64 {
            let reports = hashing(11 * (9 << 30) + 7 * step, 1_100, false);
            followed.round((11 + 5 * step) * 60, &reports);
        }
        assert_eq!(
            followed.alive,
            vec![(11 * 60, Followed::unix_ms(11 * 60))],
            "only the stretch that kept pace"
        );
        assert!(
            matches!(&followed.cancelled, Some((1_260, reason)) if reason.contains("under the floor")),
            "{:?}",
            followed.cancelled
        );
    }

    /// What the planner is told about the hashing: when a stretch last
    /// kept to the floor, and when this leader saw the hashing end. A
    /// leader whose first sight is of a finished hash saw no end.
    #[test]
    fn the_watch_says_when_the_hashing_last_kept_pace_and_when_it_ended() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let at = |minute: u32| start + MINUTE * minute;
        let seen = |clocks: &Watch, minute: u32| {
            let pace = clocks.hashing(MoveId(1), at(minute)).unwrap();
            (pace.kept_pace_ms_ago, pace.finished_ms_ago)
        };
        let phase = MovePhase::SourceFenced;
        clocks.hashed(MoveId(1), phase, counts(1 << 30, 10), false, at(0));
        assert_eq!(seen(&clocks, 0), (None, None));
        clocks.hashed(MoveId(1), phase, counts(9 << 30, 90), false, at(9));
        assert_eq!(seen(&clocks, 9), (None, None), "not a whole window yet");
        clocks.hashed(MoveId(1), phase, counts(10 << 30, 100), false, at(10));
        assert_eq!(seen(&clocks, 10), (Some(0), None));
        assert_eq!(seen(&clocks, 13), (Some(180_000), None));
        clocks.hashed(MoveId(1), phase, counts(14 << 30, 140), true, at(14));
        assert_eq!(seen(&clocks, 14), (Some(240_000), Some(0)));
        // A repeat of the report doesn't move the end.
        clocks.hashed(MoveId(1), phase, counts(14 << 30, 140), true, at(15));
        assert_eq!(seen(&clocks, 16), (Some(360_000), Some(120_000)));

        let mut late = Watch::default();
        late.hashed(MoveId(1), phase, counts(14 << 30, 140), true, at(15));
        assert_eq!(seen(&late, 16), (None, None), "it never saw it unfinished");
    }

    /// Drive an import that gains `gain(step)` bytes in each `step_secs`
    /// for up to `steps`, committing progress to the record as the council
    /// would. `Some((step, reason))` when the leader cancels it.
    fn drive(
        step_secs: u64,
        steps: u64,
        mut gain: impl FnMut(u64) -> u64,
    ) -> (MoveRecord, Option<(u64, String)>) {
        drive_counts(step_secs, steps, |step| (gain(step), 0))
    }

    /// The same, gaining `gain(step)` bytes and entries in each step.
    fn drive_counts(
        step_secs: u64,
        steps: u64,
        mut gain: impl FnMut(u64) -> (u64, u64),
    ) -> (MoveRecord, Option<(u64, String)>) {
        use crate::moves::MoveChange;
        let mut clocks = Watch::default();
        let start = Instant::now();
        let mut moving = importing_record();
        let (mut bytes, mut entries) = (0, 0);
        assert_eq!(round(&mut clocks, &moving, bytes, start, 1), None);
        for step in 1..=steps {
            let (more_bytes, more_entries) = gain(step);
            bytes += more_bytes;
            entries += more_entries;
            let now = start + Duration::from_secs(step * step_secs);
            let unix_ms = 1 + step * step_secs * 1000;
            let reports = importing_counts(bytes, entries);
            match round_with(&mut clocks, &moving, &reports, now, unix_ms) {
                None => {}
                Some(MoveChange::Progress {
                    bytes,
                    entries,
                    at_unix_ms,
                    ..
                }) => {
                    moving.imported_bytes = bytes;
                    moving.imported_entries = entries;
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
            "target b wrote only 14 B and 0 entries of default/web-0's volumes in 10 minutes \
             (21 B and 0 entries so far), under the floor of 64 KiB or one entry a second"
        );
        assert_eq!(record.imported_bytes, 0);
        assert_eq!(
            record.changed_at_unix_ms, 1,
            "the record's clock never moved"
        );
    }

    /// #3176: a maildir of empty files moves no bytes at all. On a disk
    /// that syncs ten files a second it's a healthy copy: never cancelled,
    /// and committed to the record, which keeps the entries.
    #[test]
    fn a_volume_of_empty_files_is_on_course_by_its_entries() {
        let (record, cancelled) = drive_counts(30, 200, |_| (0, 300));
        assert_eq!(cancelled, None);
        assert!(record.imported_entries > 50_000, "{record:?}");
        assert!(record.changed_at_unix_ms > 90 * 60_000, "{record:?}");
    }

    /// #3176: tiny files, a few bytes each, at a file every two seconds
    /// stay under the floor by bytes and entries alike, and still end.
    #[test]
    fn tiny_files_under_the_floor_by_both_counts_still_end() {
        let (_, cancelled) = drive_counts(30, 100, |_| (15 * 100, 15));
        let (step, reason) = cancelled.expect("a trickle of files must be cancelled");
        assert_eq!(step, 21, "a whole window after the first entries");
        assert_eq!(
            reason,
            "target b wrote only 29.3 KiB and 300 entries of default/web-0's volumes in 10 \
             minutes (30.8 KiB and 315 entries so far), under the floor of 64 KiB or one entry \
             a second"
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
        clocks.progressed(
            MoveId(1),
            MovePhase::SourceFenced,
            counts(40 << 30, 0),
            start,
        );
        assert_eq!(
            clocks.pace(MoveId(1)),
            Some(ImportPace {
                bytes: 40 << 30,
                entries: 0,
                gained_bytes: 0,
                gained_entries: 0,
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
            proptest::prop_assert!(reason.contains("under the floor of 64 KiB or one entry a second"), "{}", reason);
            proptest::prop_assert_eq!(record.changed_at_unix_ms, 1);
        }
    }

    /// #3178: what the leader notes for people comes from its watch: the
    /// hashing, its end, then the copy, each with when it last grew.
    #[test]
    fn the_watch_says_how_far_the_transfer_is_and_when_it_last_grew() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let phase = MovePhase::SourceFenced;
        let at = |secs: u64| start + Duration::from_secs(secs);
        let unix = |secs: u64| 1_000_000 + secs * 1000;
        assert_eq!(clocks.transfer(MoveId(1), at(0), unix(0)), None);
        clocks.hashed(MoveId(1), phase, counts(1 << 30, 10), false, at(0));
        clocks.hashed(MoveId(1), phase, counts(1 << 30, 10), false, at(20));
        let noted = |clocks: &Watch, secs| clocks.transfer(MoveId(1), at(secs), unix(secs));
        assert_eq!(
            noted(&clocks, 30),
            Some(Transfer {
                stage: TransferStage::Hashing,
                bytes: 1 << 30,
                entries: 10,
                attempt: 1,
                started_at_unix_ms: 1,
                hashing_started_at_unix_ms: Some(1),
                grew_at_unix_ms: unix(0),
            }),
            "it last grew at its first sight"
        );
        clocks.hashed(MoveId(1), phase, counts(2 << 30, 20), true, at(40));
        assert_eq!(
            noted(&clocks, 45).map(|transfer| (transfer.stage, transfer.grew_at_unix_ms)),
            Some((TransferStage::Hashed, unix(40)))
        );
        clocks.progressed(MoveId(1), phase, counts(0, 3), at(50));
        assert_eq!(
            noted(&clocks, 50),
            Some(Transfer {
                stage: TransferStage::Copying,
                bytes: 0,
                entries: 3,
                attempt: 1,
                started_at_unix_ms: 1,
                hashing_started_at_unix_ms: Some(1),
                grew_at_unix_ms: unix(50),
            })
        );
    }

    /// What the target reports of its import in the attempt it started at
    /// `started`.
    fn importing_attempt(started: u64, bytes: u64) -> BTreeSet<MoveReport> {
        BTreeSet::from([MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes,
            entries: 0,
            started_at_unix_ms: started,
        }])
    }

    /// What the source reports of its hashing in the attempt it started at
    /// `started`.
    fn hashing_attempt(started: u64, bytes: u64, done: bool) -> MoveReport {
        MoveReport::Hashing {
            id: MoveId(1),
            node: NodeId("a".into()),
            bytes,
            entries: 0,
            done,
            started_at_unix_ms: started,
        }
    }

    /// #3175, the issue's case: an import fails at 5 GiB and starts again
    /// from zero. The leader used to keep the furthest count and see no
    /// growth until the retry passed 5 GiB, so a retry copying at full
    /// speed was cancelled as stalled. Now the retry's later start makes
    /// it a new attempt, followed from its own first byte.
    #[test]
    fn a_retried_import_counts_from_its_own_start() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        for minute in 1..=5u64 {
            let reports = importing_attempt(1_000, minute << 30);
            let now = start + MINUTE * minute as u32;
            let change = round_with(&mut clocks, &moving, &reports, now, 2);
            assert!(
                !matches!(change, Some(crate::moves::MoveChange::Cancel { .. })),
                "{change:?}"
            );
        }
        // It fails; the retry copies 100 MiB a minute, far above the floor,
        // and needs 50 minutes to pass the first attempt's count.
        for minute in 6..=30u64 {
            let reports = importing_attempt(9_000, (minute - 5) * (100 << 20));
            let now = start + MINUTE * minute as u32;
            let change = round_with(&mut clocks, &moving, &reports, now, 2);
            assert!(
                !matches!(change, Some(crate::moves::MoveChange::Cancel { .. })),
                "minute {minute}: {change:?}"
            );
        }
        assert_eq!(clocks.pace(MoveId(1)).unwrap().bytes, 25 * (100 << 20));
    }

    /// Review of #3175: a target whose wall clock went back across a
    /// restart (an NTP step, a boot before the clock was set) starts its
    /// retry "before" the attempt that died. The retry is still the new
    /// attempt: the leader holds the attempt that arrived last, and never
    /// orders the starts. Ordering them cancelled this healthy copy as
    /// stalled.
    #[test]
    fn a_retry_whose_clock_went_back_is_still_the_new_attempt() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        let mut reports = BTreeSet::new();
        for minute in 1..=5u64 {
            take_reports(
                &mut reports,
                importing_attempt(9_000_000, minute << 30)
                    .into_iter()
                    .collect(),
            );
            let now = start + MINUTE * minute as u32;
            round_with(&mut clocks, &moving, &reports, now, 2);
        }
        for minute in 6..=30u64 {
            take_reports(
                &mut reports,
                importing_attempt(1_000, (minute - 5) * (100 << 20))
                    .into_iter()
                    .collect(),
            );
            prune_reports(&mut reports, std::slice::from_ref(&moving));
            let now = start + MINUTE * minute as u32;
            let change = round_with(&mut clocks, &moving, &reports, now, 2);
            assert!(
                !matches!(change, Some(crate::moves::MoveChange::Cancel { .. })),
                "minute {minute}: {change:?}"
            );
        }
        assert_eq!(reports, importing_attempt(1_000, 25 * (100 << 20)));
        assert_eq!(clocks.pace(MoveId(1)).unwrap().bytes, 25 * (100 << 20));
    }

    /// #3175, the hashing's side: a source whose Bun restarted late in a
    /// long hash hashes again from zero. That's a new attempt, not a stall.
    #[test]
    fn a_hashing_that_starts_again_counts_from_its_own_start() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        let waiting = MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes: 0,
            entries: 0,
            started_at_unix_ms: 1,
        };
        for minute in 1..=30u64 {
            let hashing = if minute <= 8 {
                hashing_attempt(1_000, minute * (4 << 30), false)
            } else {
                hashing_attempt(9_000, (minute - 8) * (2 << 30), false)
            };
            let reports = BTreeSet::from([hashing, waiting.clone()]);
            let now = start + MINUTE * minute as u32;
            match round_with(&mut clocks, &moving, &reports, now, 2) {
                None | Some(crate::moves::MoveChange::Alive { .. }) => {}
                Some(other) => panic!("minute {minute}: {other:?}"),
            }
        }
        assert_eq!(
            clocks.hashing(MoveId(1), start).unwrap().bytes,
            22 * (2 << 30)
        );
    }

    /// #3175: a source that hashes again after the copy has begun (its Bun
    /// restarted, so it has no manifests to serve chunks from) means the
    /// copy starts over. The leader follows the hashing again rather than
    /// timing a copy that can't grow until the hash is done.
    #[test]
    fn a_source_that_hashes_again_mid_copy_is_followed_as_hashing_again() {
        let mut clocks = Watch::default();
        let start = Instant::now();
        let moving = importing_record();
        let copying = |minute: u64| {
            let mut reports = importing_attempt(2_000, minute << 30);
            reports.insert(hashing_attempt(1_000, 9 << 30, true));
            reports
        };
        for minute in 1..=3u64 {
            let now = start + MINUTE * minute as u32;
            round_with(&mut clocks, &moving, &copying(minute), now, 2);
        }
        assert!(clocks.pace(MoveId(1)).is_some());
        for minute in 4..=25u64 {
            // The target's retry waits for the manifests; the source hashes.
            let mut reports = importing_attempt(8_000, 0);
            reports.insert(hashing_attempt(7_000, (minute - 3) * (1 << 30), false));
            let now = start + MINUTE * minute as u32;
            match round_with(&mut clocks, &moving, &reports, now, 2) {
                None | Some(crate::moves::MoveChange::Alive { .. }) => {}
                Some(other) => panic!("minute {minute}: {other:?}"),
            }
        }
        assert_eq!(clocks.pace(MoveId(1)), None, "the copy starts over");
        assert_eq!(
            clocks.transfer(MoveId(1), start, 1).map(|seen| seen.stage),
            Some(TransferStage::Hashing)
        );
    }

    /// Only the latest attempt's report is kept, though it has counted
    /// less than an earlier one.
    #[test]
    fn the_latest_attempts_report_is_kept_though_it_counted_less() {
        let mut reports = BTreeSet::new();
        take_reports(
            &mut reports,
            vec![
                importing_attempt(5, 5 << 30).pop_first().unwrap(),
                hashing_attempt(1, 9 << 30, true),
            ],
        );
        // The same attempt goes on; then each node starts over, one of
        // them with a clock that went back.
        take_reports(&mut reports, vec![hashing_attempt(1, 9 << 30, true)]);
        take_reports(
            &mut reports,
            vec![
                importing_attempt(2, 1 << 20).pop_first().unwrap(),
                hashing_attempt(3, 1 << 30, false),
            ],
        );
        prune_reports(&mut reports, &[record(1)]);
        let mut expected = importing_attempt(2, 1 << 20);
        expected.insert(hashing_attempt(3, 1 << 30, false));
        assert_eq!(reports, expected);
    }

    #[test]
    fn only_an_imports_latest_progress_is_kept() {
        let report = |bytes| MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes,
            entries: 0,
            started_at_unix_ms: 1,
        };
        let mut reports = BTreeSet::from([report(10), report(30), report(20)]);
        prune_reports(&mut reports, &[record(1)]);
        assert_eq!(reports, BTreeSet::from([report(30)]));
    }
}
