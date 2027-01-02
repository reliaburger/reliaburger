//! The leader's pure decision of a move's next step (#657).
//!
//! The leader keeps nothing about a move that a new leader would need: the
//! record is in the council, and the nodes send their reports again on every
//! pass. So a new leader picks a move up where the council has it, and a
//! duplicated or late report can only repeat a change already applied.
//!
//! Deadlines are measured from when *this* leader first saw the move in its
//! phase ([`Context::waited_ms`]): a new leader whose clock runs ahead
//! mustn't cancel or hold a move the moment it takes over. Before
//! activation, the record's own `changed_at_unix_ms` caps that wait too,
//! with [`RECORD_CLOCK_MARGIN`] to spare for clock skew, so a move stuck
//! there still ends when leadership changes faster than its deadline
//! (#3099). A volume's transfer may take longer than that cap, so the leader
//! commits what it has measured on course to the record, which moves the
//! record's clock: [`MoveChange::Progress`] for the copy and
//! [`MoveChange::Alive`] for the hashing before it (#3138).

use std::collections::BTreeSet;

use super::node::MoveReport;
use super::types::{MoveChange, MovePhase, MoveRecord, Transfer, TransferStage};
use crate::meat::NodeId;
use crate::units::format_bytes;

/// How long a move may wait for its source and target before activation,
/// in milliseconds. After it, the leader cancels the move; the source keeps
/// (or gets back) the replica, which is always safe before activation.
pub const PREPARE_DEADLINE_MS: u64 = 10 * 60 * 1000;

/// How often, at most, the leader commits a running import's progress to
/// the move's record. A commit moves the record's `changed_at`, so a clock
/// read from the record (a new leader's, or a cap on how long a move may
/// sit before activation) sees an import that keeps copying as alive, not
/// stuck (#657 step 2 review round 2, R2S-1).
pub const PROGRESS_COMMIT_MS: u64 = 5 * 60 * 1000;

/// The most attempts a move's transfer may take (#3175). A copy or a
/// hashing that fails starts again from zero, and each attempt that keeps
/// to the floor renews the record's clock, so without a cap a node that
/// fails the same way every time would hold the replica stopped for ever.
/// Five is room for a Bun restart on each node and a flaky link or two.
pub const MAX_TRANSFER_ATTEMPTS: u32 = 5;

/// How much newer than the record's note a transfer's growth must be for
/// the leader to note it again ([`MoveChange::Counted`]), in milliseconds:
/// often enough that `relish move status` reads as live, rare enough that
/// a drain of many replicas writes a handful of entries a minute (#3178).
pub const TRANSFER_NOTE_MS: u64 = 30 * 1000;

/// How much newer than the record's clock the end of a source's hashing
/// must be for the leader to commit it ([`MoveChange::Alive`]), in
/// milliseconds. Shorter than [`PROGRESS_COMMIT_MS`], because the copy's
/// first progress owes the floor's share of whatever this leaves; long
/// next to the few milliseconds two readings of one moment can differ by,
/// so the end is committed once and not on every round.
pub const HASHED_COMMIT_MS: u64 = 60 * 1000;

/// The slowest a volume import may run, in bytes a second, measured over
/// [`IMPORT_WINDOW_MS`] or longer (#3138). The replica is stopped for as
/// long as its volumes copy, so an import that only trickles must end:
/// before this floor, a few bytes every few minutes kept a move alive for
/// ever. 64 KiB a second is far below any link or disk that works: a
/// 100 Mbit link carries about 180 times as much, a 10 Mbit one 18 times,
/// and the slowest eMMC writes megabytes a second. It is low on purpose,
/// because the copy syncs every file, and a volume of many small files
/// moves few bytes a second on a healthy node. At the floor, a gibibyte
/// takes about four and a half hours. Each file, directory or link counts
/// for [`ENTRY_BYTES`] too, so a volume of many tiny files on a disk that
/// syncs slowly keeps to the floor by its entries (#3176).
pub const IMPORT_FLOOR_BYTES_PER_SECOND: u64 = 64 * 1024;

/// The shortest stretch the leader judges an import's pace over, in
/// milliseconds: the same ten minutes a stall gets, so a pause is never
/// read as a trickle.
pub const IMPORT_WINDOW_MS: u64 = PREPARE_DEADLINE_MS;

/// What an import must have written in `over_ms` to be at the floor.
pub fn import_floor_bytes(over_ms: u64) -> u64 {
    let bytes = u128::from(IMPORT_FLOOR_BYTES_PER_SECOND) * u128::from(over_ms) / 1000;
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// An import's pace as this leader has measured it: what the target had
/// written and made the last time its counts grew, and how much of that
/// came in since the leader's last mark. The leader marks at the import's first
/// byte (or at its own first sight of an import already under way), and
/// again each time a stretch turns out [`Course::OnCourse`].
///
/// Not at its first sight of the import: until the source has hashed the
/// volume the target has nothing to write, and that wait isn't the copy's
/// pace. The hashing has its own measure, [`HashingPace`].
///
/// The stretch ends at the last growth, not now. An import whose bytes are
/// all in still has files to sync and a receipt to write; nothing grows
/// then, so it's never judged slow, and only the stall deadline runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportPace {
    /// Bytes the target had written at its last growth.
    pub bytes: u64,
    /// Files, directories and links it had made by then.
    pub entries: u64,
    /// How many bytes it wrote since the mark.
    pub gained_bytes: u64,
    /// How many entries it made since the mark.
    pub gained_entries: u64,
    /// From the mark to the last growth, in milliseconds.
    pub over_ms: u64,
}

/// Whether an import, or the hashing before it, keeps to the floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Course {
    /// The stretch is shorter than [`IMPORT_WINDOW_MS`]: too soon to say.
    Measuring,
    /// At or above the floor over the stretch: the leader marks again.
    OnCourse,
    /// Below the floor over the stretch: the leader cancels the move.
    TooSlow,
}

/// What one entry (a file, a directory or a link) counts for when the
/// source's hashing or the target's copy is held to the floor, in bytes: a
/// second's worth, so a node that describes or makes one entry a second
/// keeps to the floor whatever the files hold. Hashing a volume of many
/// tiny files is all opens and seeks and hardly any bytes, and copying one
/// is all creates and syncs (#3176); counting bytes alone would call a
/// healthy disk slow.
pub const ENTRY_BYTES: u64 = IMPORT_FLOOR_BYTES_PER_SECOND;

/// What `gained_bytes` and `gained_entries` count for against the floor.
fn worth(gained_bytes: u64, gained_entries: u64) -> u64 {
    gained_bytes.saturating_add(gained_entries.saturating_mul(ENTRY_BYTES))
}

/// Judge a stretch of `over_ms` in which `gained_bytes` arrived and
/// `gained_entries` were described or made.
pub fn course_over(gained_bytes: u64, gained_entries: u64, over_ms: u64) -> Course {
    let gained = worth(gained_bytes, gained_entries);
    if over_ms < IMPORT_WINDOW_MS {
        Course::Measuring
    } else if gained >= import_floor_bytes(over_ms) {
        Course::OnCourse
    } else {
        Course::TooSlow
    }
}

impl ImportPace {
    /// Judge the stretch.
    pub fn course(self) -> Course {
        course_over(self.gained_bytes, self.gained_entries, self.over_ms)
    }
}

/// The pace of a source's hashing as this leader has measured it, from its
/// first sight of the hashing: the counts at their last growth, and what
/// was gained since the leader's last mark. Judged like an import, with
/// each entry counting for [`ENTRY_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashingPace {
    /// Bytes the source had read at the last growth.
    pub bytes: u64,
    /// Entries it had described by then.
    pub entries: u64,
    /// Bytes read since the mark.
    pub gained_bytes: u64,
    /// Entries described since the mark.
    pub gained_entries: u64,
    /// From the mark to the last growth, in milliseconds.
    pub over_ms: u64,
    /// Whether the source says its manifests are built.
    pub done: bool,
    /// How long ago a stretch this leader measured last kept to the floor,
    /// in milliseconds: when its mark last moved up. `None` until this
    /// leader has measured a whole window on course.
    pub kept_pace_ms_ago: Option<u64>,
    /// How long ago this leader saw the source go from hashing to done, in
    /// milliseconds. `None` while it hashes, and for a leader that never
    /// saw it unfinished.
    pub finished_ms_ago: Option<u64>,
}

impl HashingPace {
    /// Judge the stretch.
    pub fn course(self) -> Course {
        course_over(self.gained_bytes, self.gained_entries, self.over_ms)
    }
}

/// How long the target has, after activation, to say it tried to start the
/// replica, in milliseconds. After it the move needs recovery.
pub const START_DEADLINE_MS: u64 = 10 * 60 * 1000;

/// How long the replica has, once started on the target, to turn healthy,
/// in milliseconds. After it the move needs recovery.
pub const HEALTHY_DEADLINE_MS: u64 = 15 * 60 * 1000;

/// How long the leader lets a move sit in `phase` with no progress before
/// it acts, in milliseconds: before activation it cancels the move
/// ([`PREPARE_DEADLINE_MS`]), after it the move needs recovery
/// ([`START_DEADLINE_MS`], [`HEALTHY_DEADLINE_MS`]). `None` for a phase the
/// leader leaves at once, or one that has ended. The leader measures from
/// when it first saw the move in the phase, so a reader of the record's
/// own clock (`relish wtf`) takes this as the least it can be.
pub fn phase_deadline_ms(phase: MovePhase) -> Option<u64> {
    match phase {
        MovePhase::Requested | MovePhase::Prepared | MovePhase::SourceFenced => {
            Some(PREPARE_DEADLINE_MS)
        }
        MovePhase::ActivationAuthorised => Some(START_DEADLINE_MS),
        MovePhase::SourceIndependent => Some(HEALTHY_DEADLINE_MS),
        MovePhase::StateReady
        | MovePhase::Active
        | MovePhase::Completed
        | MovePhase::Cancelled
        | MovePhase::RecoveryRequired
        | MovePhase::Released => None,
    }
}

/// How much longer than a deadline a move must have sat in its phase by
/// the record's clock (the time another leader wrote into it) before this
/// leader acts on that clock alone. Three times leaves twice the deadline,
/// twenty minutes before activation, for the two leaders' clocks to
/// disagree. Used only before activation, where the step it forces, a
/// cancel, is always safe.
pub const RECORD_CLOCK_MARGIN: u64 = 3;

/// How the leader sees a move's source or target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeHealth {
    /// Alive in gossip, and taking work.
    Up,
    /// Alive, but cordoned: it takes no new work.
    Cordoned,
    /// Dead, gone or unknown to gossip.
    Down,
    /// Retired from the cluster for good.
    Retired,
}

impl NodeHealth {
    fn describe(self) -> &'static str {
        match self {
            NodeHealth::Up => "up",
            NodeHealth::Cordoned => "cordoned",
            NodeHealth::Down => "down",
            NodeHealth::Retired => "retired",
        }
    }
}

/// What the leader knows when it plans a move's next step.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    /// Reports the nodes have sent.
    pub reports: &'a BTreeSet<MoveReport>,
    /// The app's current spec fingerprint, or `None` when the app is gone.
    pub spec_fingerprint: Option<&'a str>,
    /// The node the council places the replica on, or `None` when a stop
    /// or a scale-in has taken it away.
    pub placed_on: Option<&'a NodeId>,
    /// The source as the leader sees it.
    pub source: NodeHealth,
    /// The target as the leader sees it.
    pub target: NodeHealth,
    /// How long this leader has watched the move in its current phase, in
    /// milliseconds.
    pub waited_ms: u64,
    /// Now, in milliseconds since the Unix epoch, for the change's record.
    pub now_unix_ms: u64,
    /// The pace of the move's volume import, once this leader has heard
    /// the target report a byte of one.
    pub import: Option<ImportPace>,
    /// The pace of the source's hashing of the move's volumes, once this
    /// leader has heard the source report it.
    pub hashing: Option<HashingPace>,
    /// Whether the app is stopped (`relish stop`), which a restore reads
    /// (#2115).
    pub app_stopped: bool,
    /// How far the move's volumes have got as this leader sees it: the
    /// copy once it has started, the hashing before it.
    pub transfer: Option<Transfer>,
    /// For an app whose replica runs under a writer lease (#2114), the
    /// leader's count of its home's lease; `None` for an app with no
    /// lease. Read only by a restore that skips its home's fence
    /// ([`skips_home_fence`]).
    pub writer_lease: Option<LeaseCount>,
}

/// The leader's count of a replica's writer lease, for a restore that
/// waits for it (#2114).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseCount {
    /// How much longer, in milliseconds, the home may still hold the
    /// lease: the lease and its margin from its last grant or this
    /// leader's takeover, or a recovered council's hold.
    pub left_ms: u64,
    /// Whether this leader has granted the home a lease since it took
    /// over: the home is renewing, so it isn't powered off.
    pub renewed: bool,
}

/// The progress to commit for a move whose target is importing its volumes:
/// the record unchanged for [`PROGRESS_COMMIT_MS`], and enough more bytes
/// and entries than it holds to have kept to the floor since. A trickle is
/// never committed, so it never moves the record's clock (#3138). Not once
/// the copy is in: the move advances then.
fn progress_due(record: &MoveRecord, context: &Context<'_>) -> Option<MoveChange> {
    if record.phase != MovePhase::SourceFenced || !record.carries_volumes {
        return None;
    }
    let mut furthest: Option<(u64, u64, u64)> = None;
    for report in context.reports {
        match report {
            MoveReport::Imported { id, node, .. } if *id == record.id && *node == record.target => {
                return None;
            }
            MoveReport::Importing {
                id,
                node,
                bytes,
                entries,
                started_at_unix_ms,
            } if *id == record.id && *node == record.target => {
                furthest = furthest.max(Some((*bytes, *entries, *started_at_unix_ms)));
            }
            _ => {}
        }
    }
    // Only the attempt the record's note names: what it has imported is
    // the baseline, and a copy is noted (a retry's note clears it) before
    // its progress counts (#3175).
    let (bytes, entries, started_at_unix_ms) =
        furthest.filter(|(bytes, entries, started_at)| {
            let noted = record.transfer.is_some_and(|noted| {
                noted.stage == TransferStage::Copying && noted.started_at_unix_ms == *started_at
            });
            noted
                && *bytes >= record.imported_bytes
                && *entries >= record.imported_entries
                && (*bytes, *entries) != (record.imported_bytes, record.imported_entries)
        })?;
    let unchanged_ms = context
        .now_unix_ms
        .saturating_sub(record.changed_at_unix_ms);
    let gained = worth(
        bytes - record.imported_bytes,
        entries - record.imported_entries,
    );
    (unchanged_ms >= PROGRESS_COMMIT_MS && gained >= import_floor_bytes(unchanged_ms)).then_some(
        MoveChange::Progress {
            id: record.id,
            epoch: record.epoch,
            bytes,
            entries,
            started_at_unix_ms,
            at_unix_ms: context.now_unix_ms,
        },
    )
}

/// The pace of a running import that is under the floor: the move's
/// volumes are copying (the source is fenced, the target's copy isn't in)
/// and the stretch this leader measured is [`Course::TooSlow`].
fn too_slow(record: &MoveRecord, context: &Context<'_>) -> Option<ImportPace> {
    if record.phase != MovePhase::SourceFenced || !record.carries_volumes {
        return None;
    }
    let imported = context.reports.contains(&MoveReport::Imported {
        id: record.id,
        epoch: record.epoch,
        node: record.target.clone(),
    });
    context
        .import
        .filter(|pace| !imported && pace.course() == Course::TooSlow)
}

/// The source's hashing of the move's volumes, while it is what the move
/// waits for: the source is fenced, the target has written no byte yet, and
/// the source hasn't said its manifests are built.
fn still_hashing(record: &MoveRecord, context: &Context<'_>) -> Option<HashingPace> {
    if record.phase != MovePhase::SourceFenced || !record.carries_volumes {
        return None;
    }
    let imported = context.reports.contains(&MoveReport::Imported {
        id: record.id,
        epoch: record.epoch,
        node: record.target.clone(),
    });
    context
        .hashing
        .filter(|pace| !imported && context.import.is_none() && !pace.done)
}

/// The moment to commit as proof that a move whose source hashes is alive
/// (#3138). Nothing else moves the record's clock before the copy's first
/// byte, and the cap on a move's time before activation reads that clock,
/// so without this a healthy hash longer than the cap was cancelled.
///
/// Two moments count, and only ones this leader measured itself:
///
/// - while the source hashes, when a stretch last kept to the floor, once
///   that is [`PROGRESS_COMMIT_MS`] newer than the record's clock;
/// - when the leader saw the hashing end, until the target writes its
///   first byte, once that is [`HASHED_COMMIT_MS`] newer. The copy's first
///   [`MoveChange::Progress`] then owes the floor's share from the end of
///   the hashing, not from the last stretch.
///
/// The change carries the moment, not now, so applying it puts the record's
/// clock at the moment and the same proof is never due twice. A leader that
/// has yet to measure a whole window has no moment: leaders that change
/// faster than that commit nothing, and the cap still ends the move.
fn alive_due(record: &MoveRecord, context: &Context<'_>) -> Option<MoveChange> {
    if record.phase != MovePhase::SourceFenced || !record.carries_volumes {
        return None;
    }
    let imported = context.reports.contains(&MoveReport::Imported {
        id: record.id,
        epoch: record.epoch,
        node: record.target.clone(),
    });
    let pace = context
        .hashing
        .filter(|_| !imported && context.import.is_none())?;
    let (ms_ago, newer_by) = if pace.done {
        (pace.finished_ms_ago?, HASHED_COMMIT_MS)
    } else {
        (pace.kept_pace_ms_ago?, PROGRESS_COMMIT_MS)
    };
    let at_unix_ms = context.now_unix_ms.checked_sub(ms_ago)?;
    (at_unix_ms.checked_sub(record.changed_at_unix_ms)? >= newer_by).then_some(MoveChange::Alive {
        id: record.id,
        epoch: record.epoch,
        at_unix_ms,
    })
}

/// How far the transfer is, to note in the record for people (#3178): at
/// once for a stage or an attempt the record hasn't noted, and then when
/// the counts have grown and their growth is [`TRANSFER_NOTE_MS`] newer
/// than the note. Not once the copy is in: the move advances then. The
/// note's attempt is numbered against the record's (#3175).
fn transfer_due(record: &MoveRecord, context: &Context<'_>) -> Option<MoveChange> {
    if record.phase != MovePhase::SourceFenced || !record.carries_volumes {
        return None;
    }
    let imported = context.reports.contains(&MoveReport::Imported {
        id: record.id,
        epoch: record.epoch,
        node: record.target.clone(),
    });
    let seen = context
        .transfer
        .filter(|_| !imported)?
        .numbered_after(record.transfer.as_ref());
    let seen = &seen;
    let due = match &record.transfer {
        None => true,
        Some(noted) if noted.stage != seen.stage || noted.attempt != seen.attempt => {
            noted.followed_by(seen)
        }
        Some(noted) => {
            noted.followed_by(seen)
                && seen.grew_at_unix_ms >= noted.grew_at_unix_ms.saturating_add(TRANSFER_NOTE_MS)
        }
    };
    due.then_some(MoveChange::Counted {
        id: record.id,
        epoch: record.epoch,
        transfer: *seen,
    })
}

/// "1 entry", "340 entries".
fn entries(count: u64) -> String {
    if count == 1 {
        "1 entry".to_string()
    } else {
        format!("{count} entries")
    }
}

/// How long a leader holds a running app's restore whose home gossip has
/// lost but this leader doesn't yet call down, before it cancels: past the
/// leader's own `DOWN_AFTER`, so a request made just after the home died
/// isn't cancelled as "home is up" (#3265 review).
pub const RESTORE_HOME_GRACE_MS: u64 = 2 * 60 * 1000;

/// Whether the operator stated `record`'s home is powered off.
fn home_stated_off(record: &MoveRecord) -> bool {
    record
        .restore
        .as_ref()
        .and_then(|restore| restore.home_off.as_deref())
        == Some(record.source.0.as_str())
}

/// Whether `record` is a restore going on without its home's fence, on the
/// operator's word that the home is powered off (#3265 review): the home
/// hasn't reported `Fenced` for it. Such a home may be cut off rather than
/// off, so a standby-protected app's restore waits out its writer lease
/// before activating (#2114).
pub fn skips_home_fence(record: &MoveRecord, reports: &BTreeSet<MoveReport>) -> bool {
    record.is_restore()
        && home_stated_off(record)
        && !reports.contains(&MoveReport::Fenced {
            id: record.id,
            epoch: record.epoch,
            node: record.source.clone(),
        })
}

/// How much later than the noted end a restore's wait for its home's
/// writer lease must end before the leader notes it again. The note is for
/// people; a few seconds of a leader's rounds aren't worth a Raft entry.
/// A home that keeps renewing is noted again only once the noted end has
/// passed (#3335).
pub const LEASE_NOTE_SLACK_MS: u64 = 5_000;

/// How much longer `record`'s home may hold its writer lease, if `record`
/// must wait for it before activating: a restore that skips its home's
/// fence, of an app under a lease, whose lease hasn't run out by this
/// leader's count.
fn lease_left(record: &MoveRecord, context: &Context<'_>) -> Option<LeaseCount> {
    context
        .writer_lease
        .filter(|count| count.left_ms > 0 && skips_home_fence(record, context.reports))
}

/// The change that takes `record` one step further, if there is one.
pub fn next(record: &MoveRecord, context: Context<'_>) -> Option<MoveChange> {
    let advance = |to: MovePhase| MoveChange::Advance {
        id: record.id,
        epoch: record.epoch,
        to,
        at_unix_ms: context.now_unix_ms,
    };
    let cancel = |reason: String| MoveChange::Cancel {
        id: record.id,
        reason,
        at_unix_ms: context.now_unix_ms,
    };
    let hold = |reason: String| MoveChange::RecoveryRequired {
        id: record.id,
        reason,
        at_unix_ms: context.now_unix_ms,
    };
    let release = |reason: String| MoveChange::Resolve {
        id: record.id,
        reason,
        at_unix_ms: context.now_unix_ms,
    };
    let seen = |report: MoveReport| context.reports.contains(&report);
    let waited = context.waited_ms;

    let activated = record.phase.activated() || record.phase == MovePhase::RecoveryRequired;
    if record.phase.is_finished() && record.phase != MovePhase::RecoveryRequired {
        return None;
    }

    if !activated {
        match context.spec_fingerprint {
            None => return Some(cancel(format!("app {} was deleted", record.replica.app))),
            Some(current) if current != record.spec_fingerprint => {
                return Some(cancel(format!(
                    "app {} has a new spec; move it again once it has rolled out",
                    record.replica.app
                )));
            }
            Some(_) => {}
        }
        let source_gone = matches!(context.source, NodeHealth::Down | NodeHealth::Retired);
        if record.is_restore() {
            // A restore replaces the volumes of an app nothing runs: it's
            // stopped, or its only home is dead (#2115). Started again, or
            // with its home back, the app may write to the copy being
            // replaced, so the restore stops.
            if let Some(node) = context
                .placed_on
                .filter(|node| !context.app_stopped && *node != &record.source)
            {
                return Some(cancel(format!(
                    "{} was placed on {node} before the restore activated",
                    record.replica
                )));
            }
            // The API admits a running app's restore once gossip can't
            // see its home, and this leader calls a node down only after
            // its own [`RESTORE_HOME_GRACE_MS`]-bounded watch: hold while
            // the two catch up rather than cancel (#3265 review).
            if !context.app_stopped && !source_gone {
                if waited <= RESTORE_HOME_GRACE_MS {
                    return None;
                }
                return Some(cancel(format!(
                    "app {} isn't stopped and its home {} is {}; stop it and restore again",
                    record.replica.app,
                    record.source,
                    context.source.describe()
                )));
            }
        } else if context.placed_on != Some(&record.source) {
            return Some(cancel(format!(
                "{} is no longer placed on {}: the app was stopped or scaled in",
                record.replica, record.source
            )));
        }
        if context.target != NodeHealth::Up {
            return Some(cancel(format!(
                "target {} is {}",
                record.target,
                context.target.describe()
            )));
        }
        let fenced = seen(MoveReport::Fenced {
            id: record.id,
            epoch: record.epoch,
            node: record.source.clone(),
        });
        // A restore reads nothing from its source, and a dead home is the
        // case it exists for: the epoch activation hands the target keeps a
        // returning home from running the replica (#2115).
        // A restore goes on without its home's fence only on the
        // operator's word that the home is powered off: gossip can't tell a
        // dead node from a cut-off one still running the app (#3265
        // review).
        if source_gone && !fenced && record.is_restore() && !home_stated_off(record) {
            return Some(cancel(format!(
                "home {} is {} and never fenced the replica; if it's powered off, restore \
                 again with {} {}",
                record.source,
                context.source.describe(),
                crate::moves::restore::node_is_off_flag(),
                record.source
            )));
        }
        if source_gone && !fenced && !record.is_restore() {
            return Some(cancel(format!(
                "source {} is {} and never fenced the replica; ordinary failover takes it",
                record.source,
                context.source.describe()
            )));
        }
        {
            let refusal = context.reports.iter().find_map(|report| match report {
                MoveReport::Refused { id, node, reason }
                    if *id == record.id && (node == &record.source || node == &record.target) =>
                {
                    Some(format!("{node} can't take part: {reason}"))
                }
                _ => None,
            });
            if let Some(reason) = refusal {
                return Some(cancel(reason));
            }
            let failed = context.reports.iter().find_map(|report| match report {
                MoveReport::RestoreFailed {
                    id,
                    node,
                    code,
                    reason,
                } if *id == record.id && *node == record.target && record.is_restore() => {
                    Some((code.clone(), reason.clone()))
                }
                _ => None,
            });
            if let Some((code, reason)) = failed {
                return Some(MoveChange::RestoreFailed {
                    id: record.id,
                    reason: match crate::moves::restore::hint(&code) {
                        Some(hint) => format!(
                            "{} couldn't restore the archive ({code}): {reason}; {hint}",
                            record.target
                        ),
                        None => format!(
                            "{} couldn't restore the archive ({code}): {reason}",
                            record.target
                        ),
                    },
                    code,
                    at_unix_ms: context.now_unix_ms,
                });
            }
        }
        if let Some(noted) = record
            .transfer
            .filter(|noted| noted.attempt > MAX_TRANSFER_ATTEMPTS)
        {
            // A restore that keeps starting again is usually a store that
            // keeps failing: say which, and how to try again.
            return Some(cancel(match &record.restore {
                Some(restore) => format!(
                    "the restore of {}'s volumes from {} started again {} times, more than \
                     the {} attempts a move allows; now {}. Check that the store answers, \
                     then run relish snapshot restore again",
                    record.replica,
                    restore.from,
                    noted.attempt - 1,
                    MAX_TRANSFER_ATTEMPTS,
                    noted.describe()
                ),
                None => format!(
                    "the transfer of {}'s volumes started again {} times, more than the {} \
                     attempts a move allows; now {}",
                    record.replica,
                    noted.attempt - 1,
                    MAX_TRANSFER_ATTEMPTS,
                    noted.describe()
                ),
            }));
        }
        if let Some(pace) = too_slow(record, &context) {
            return Some(cancel(format!(
                "target {} wrote only {} and {} of {}'s volumes in {} minutes ({} and {} so \
                 far), under the floor of {} KiB or one entry a second",
                record.target,
                format_bytes(pace.gained_bytes),
                entries(pace.gained_entries),
                record.replica,
                pace.over_ms / 60_000,
                format_bytes(pace.bytes),
                entries(pace.entries),
                IMPORT_FLOOR_BYTES_PER_SECOND / 1024
            )));
        }
        let hashing = still_hashing(record, &context);
        if let Some(pace) = hashing.filter(|pace| pace.course() == Course::TooSlow) {
            return Some(cancel(format!(
                "source {} hashed only {} and {} of {}'s volumes in {} minutes ({} and {} so \
                 far), under the floor of {} KiB or one entry a second; the copy to {} hadn't \
                 started",
                record.source,
                format_bytes(pace.gained_bytes),
                entries(pace.gained_entries),
                record.replica,
                pace.over_ms / 60_000,
                format_bytes(pace.bytes),
                entries(pace.entries),
                IMPORT_FLOOR_BYTES_PER_SECOND / 1024,
                record.target
            )));
        }
        if let Some(progress) = progress_due(record, &context) {
            return Some(progress);
        }
        if waited > PREPARE_DEADLINE_MS
            && let Some(pace) = hashing
        {
            return Some(cancel(format!(
                "source {} was still hashing {}'s volumes and hashed nothing more for {} \
                 minutes ({} and {} so far); the copy to {} hadn't started",
                record.source,
                record.replica,
                PREPARE_DEADLINE_MS / 60_000,
                format_bytes(pace.bytes),
                entries(pace.entries),
                record.target
            )));
        }
        // After the stall, so nothing that stopped is committed alive;
        // before the cap, which is for a move no leader has proof of.
        if waited <= PREPARE_DEADLINE_MS
            && let Some(alive) = alive_due(record, &context)
        {
            return Some(alive);
        }

        // A leader that keeps changing restarts `waited` each time; the
        // record's age, with a margin for skew, bounds it.
        let record_age = context
            .now_unix_ms
            .saturating_sub(record.changed_at_unix_ms);
        // Step 2 commits an import's progress to the record, and #3138 a
        // hashing that keeps pace; both move `changed_at` on, so a long
        // transfer that keeps to the floor never reaches this.
        if waited > PREPARE_DEADLINE_MS || record_age / RECORD_CLOCK_MARGIN > PREPARE_DEADLINE_MS {
            let why = match record.phase {
                MovePhase::StateReady
                    if lease_left(record, &context).is_some_and(|c| c.renewed) =>
                {
                    format!(
                        "{}'s writer lease on {} never ran out: it kept being renewed, so {} \
                         isn't powered off",
                        record.source, record.replica, record.source
                    )
                }
                // No renewal, yet the wait never ended: each new leader
                // counts from its own takeover, and a recovered council
                // holds every grant.
                MovePhase::StateReady if lease_left(record, &context).is_some() => format!(
                    "{}'s writer lease on {} couldn't be waited out (leaders changed, or a \
                     recovered council's hold ran); retry the restore",
                    record.source, record.replica
                ),
                MovePhase::Requested => format!("target {} never said it was ready", record.target),
                MovePhase::Prepared => format!(
                    "source {} never confirmed {} stopped (its runtime still lists an instance: \
                     stopping, or failed with no confirmed exit)",
                    record.source, record.replica
                ),
                phase => format!("it stayed {phase}"),
            };
            return Some(cancel(format!(
                "{why} within {} minutes",
                PREPARE_DEADLINE_MS / 60_000
            )));
        }
        // Last: a note for people never holds up a decision.
        if let Some(counted) = transfer_due(record, &context) {
            return Some(counted);
        }
    } else {
        // After activation the replica is the target's. If a stop or a
        // scale-in has since taken it away, the target retires it the
        // ordinary way, and there's nothing left to wait for.
        // A stopped app's restore places nothing: it is done once the
        // target says the restored copy is at the live path (#3265 review).
        if record.is_restore()
            && context.placed_on.is_none()
            && record.phase == MovePhase::ActivationAuthorised
            && !seen(MoveReport::Switched {
                id: record.id,
                node: record.target.clone(),
            })
        {
            return if matches!(context.target, NodeHealth::Down | NodeHealth::Retired) {
                Some(release(format!(
                    "target {} is {} before it switched the restored copy in",
                    record.target,
                    context.target.describe()
                )))
            } else if waited > START_DEADLINE_MS {
                Some(hold(format!(
                    "{} hasn't said the restored copy of {} is in place within {} minutes",
                    record.target,
                    record.replica,
                    START_DEADLINE_MS / 60_000
                )))
            } else {
                None
            };
        }
        if context.placed_on != Some(&record.target) {
            return match record.phase {
                MovePhase::RecoveryRequired => Some(release(format!(
                    "{} is no longer placed on {}",
                    record.replica, record.target
                ))),
                phase => phase.next().map(advance),
            };
        }
        // A target that's down or retired would pin the replica to a node
        // that can't run it: let ordinary scheduling take it, as it would
        // without a move.
        if matches!(context.target, NodeHealth::Down | NodeHealth::Retired) {
            return Some(release(format!(
                "target {} is {}; the replica goes back to ordinary scheduling",
                record.target,
                context.target.describe()
            )));
        }
    }

    match record.phase {
        MovePhase::Requested => seen(MoveReport::Prepared {
            id: record.id,
            node: record.target.clone(),
        })
        .then(|| advance(MovePhase::Prepared)),
        // A restore whose home is dead has nothing to fence: the app's
        // only copy there is what the archive replaces (#2115).
        MovePhase::Prepared => (seen(MoveReport::Fenced {
            id: record.id,
            epoch: record.epoch,
            node: record.source.clone(),
        }) || (record.is_restore()
            && home_stated_off(record)
            && matches!(context.source, NodeHealth::Down | NodeHealth::Retired)))
        .then(|| advance(MovePhase::SourceFenced)),
        // A replica with no managed volume has no state to carry; one with
        // volumes waits for the target's durable, verified copy.
        MovePhase::SourceFenced => (!record.carries_volumes
            || seen(MoveReport::Imported {
                id: record.id,
                epoch: record.epoch,
                node: record.target.clone(),
            }))
        .then(|| advance(MovePhase::StateReady)),
        // A home stated off but only cut off still holds its writer lease,
        // and runs the app until it runs out: activating sooner would start
        // a second writer (#2114). The leader checks the lease again, and
        // refuses the home's renewals, as it writes the activation.
        MovePhase::StateReady => match lease_left(record, &context) {
            Some(count) => {
                let until_unix_ms = context.now_unix_ms.saturating_add(count.left_ms);
                let noted = record
                    .restore
                    .as_ref()
                    .and_then(|restore| restore.writer_lease_until_unix_ms);
                // A home that renews pushes the end on with every renewal
                // (#3335): noted again only once the noted end has passed,
                // it costs one Raft entry a lease, not one a renewal.
                noted
                    .is_none_or(|noted| {
                        until_unix_ms > noted.saturating_add(LEASE_NOTE_SLACK_MS)
                            && (!count.renewed || context.now_unix_ms >= noted)
                    })
                    .then_some(MoveChange::WriterLeaseWait {
                        id: record.id,
                        epoch: record.epoch,
                        until_unix_ms,
                    })
            }
            None => Some(advance(MovePhase::ActivationAuthorised)),
        },
        MovePhase::ActivationAuthorised => {
            if seen(MoveReport::Started {
                id: record.id,
                epoch: record.target_epoch(),
                node: record.target.clone(),
            }) {
                Some(advance(MovePhase::Active))
            } else if waited > START_DEADLINE_MS {
                Some(hold(format!(
                    "{} hasn't said it started {} within {} minutes; it keeps the replica and \
                     keeps trying, and no other node runs it until the move is resolved",
                    record.target,
                    record.replica,
                    START_DEADLINE_MS / 60_000
                )))
            } else {
                None
            }
        }
        // A cold move leaves nothing on the source that the target needs.
        MovePhase::Active => Some(advance(MovePhase::SourceIndependent)),
        MovePhase::SourceIndependent => {
            if seen(MoveReport::Healthy {
                id: record.id,
                node: record.target.clone(),
            }) {
                Some(advance(MovePhase::Completed))
            } else if waited > HEALTHY_DEADLINE_MS {
                Some(hold(format!(
                    "{} never turned healthy on {} within {} minutes",
                    record.replica,
                    record.target,
                    HEALTHY_DEADLINE_MS / 60_000
                )))
            } else {
                None
            }
        }
        MovePhase::Completed
        | MovePhase::Cancelled
        | MovePhase::RecoveryRequired
        | MovePhase::Released => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::meat::types::AppId;
    use crate::moves::types::{MoveId, MoveMode, Replica};

    fn record(phase: MovePhase) -> MoveRecord {
        MoveRecord {
            id: MoveId(1),
            replica: Replica {
                app: AppId::new("web", "default"),
                ordinal: 0,
            },
            source: NodeId("a".into()),
            target: NodeId("b".into()),
            mode: MoveMode::Cold,
            epoch: 4,
            spec_fingerprint: "v1".into(),
            phase,
            carries_volumes: false,
            volumes: Vec::new(),
            requested_by: "alice".into(),
            cause: crate::moves::MoveCause::Operator,
            requested_at_unix_ms: 1_000,
            changed_at_unix_ms: 1_000,
            imported_bytes: 0,
            imported_entries: 0,
            transfer: None,
            sized_volumes: false,
            reason: None,
            stopped_in: None,
            failover: None,
            restore: None,
        }
    }

    /// A restore of `web` from an archive, its home `a`, onto `b`.
    fn restore(phase: MovePhase) -> MoveRecord {
        MoveRecord {
            mode: MoveMode::Restore,
            carries_volumes: true,
            volumes: vec!["/data".into()],
            restore: Some(crate::moves::RestoreSource {
                from: "file:///backups".into(),
                archives: vec![crate::moves::RestoreArchive {
                    volume: "/data".into(),
                    manifest: "default/web/a/data/manifests/1-x.json".into(),
                    size_bytes: None,
                }],
                failure: None,
                home_off: None,
                app_stopped: false,
                writer_lease_until_unix_ms: None,
            }),
            ..record(phase)
        }
    }

    fn context(reports: &BTreeSet<MoveReport>, now: u64) -> Context<'_> {
        Context {
            reports,
            spec_fingerprint: Some("v1"),
            placed_on: Some(&*A),
            source: NodeHealth::Up,
            target: NodeHealth::Up,
            waited_ms: now.saturating_sub(1_000),
            now_unix_ms: now,
            import: None,
            hashing: None,
            app_stopped: false,
            transfer: None,
            writer_lease: None,
        }
    }

    /// The same, once activation has placed the replica on the target.
    fn activated(reports: &BTreeSet<MoveReport>, now: u64) -> Context<'_> {
        Context {
            placed_on: Some(&*B),
            ..context(reports, now)
        }
    }

    static A: std::sync::LazyLock<NodeId> = std::sync::LazyLock::new(|| NodeId("a".into()));
    static B: std::sync::LazyLock<NodeId> = std::sync::LazyLock::new(|| NodeId("b".into()));

    fn to(change: Option<MoveChange>) -> Option<MovePhase> {
        match change? {
            MoveChange::Advance { to, .. } => Some(to),
            MoveChange::Cancel { .. } | MoveChange::RestoreFailed { .. } => {
                Some(MovePhase::Cancelled)
            }
            MoveChange::RecoveryRequired { .. } => Some(MovePhase::RecoveryRequired),
            MoveChange::Resolve { .. } => Some(MovePhase::Released),
            MoveChange::Request { .. }
            | MoveChange::Progress { .. }
            | MoveChange::Alive { .. }
            | MoveChange::Counted { .. }
            | MoveChange::WriterLeaseWait { .. } => None,
        }
    }

    /// #2115: a restore of a stopped app waits for its live home to fence
    /// the replica, as a cold move's source does, before the target
    /// unpacks anything.
    #[test]
    fn a_restore_of_a_stopped_app_waits_for_its_live_home_to_fence() {
        let none = BTreeSet::new();
        let stopped = Context {
            placed_on: None,
            app_stopped: true,
            ..context(&none, 2_000)
        };
        assert_eq!(to(next(&restore(MovePhase::Prepared), stopped)), None);
        let fenced = BTreeSet::from([MoveReport::Fenced {
            id: MoveId(1),
            epoch: 4,
            node: A.clone(),
        }]);
        let stopped = Context {
            placed_on: None,
            app_stopped: true,
            ..context(&fenced, 2_000)
        };
        assert_eq!(
            to(next(&restore(MovePhase::Prepared), stopped)),
            Some(MovePhase::SourceFenced)
        );
    }

    /// A restore whose operator stated its home `a` is powered off.
    fn restore_home_off(phase: MovePhase) -> MoveRecord {
        let mut record = restore(phase);
        if let Some(restore) = record.restore.as_mut() {
            restore.home_off = Some("a".into());
        }
        record
    }

    /// #3265 review: with its home down and the operator's word that it's
    /// powered off, a restore goes on without the home's fence, where a
    /// cold move would be cancelled. Without that word, gossip's "down"
    /// might be a cut-off node still running the app, so the restore is
    /// cancelled and the reason names the flag.
    #[test]
    fn a_restore_goes_on_without_a_dead_homes_fence_only_on_the_operators_word() {
        let none = BTreeSet::new();
        let dead_home = Context {
            source: NodeHealth::Down,
            ..context(&none, 2_000)
        };
        assert_eq!(
            to(next(&restore_home_off(MovePhase::Prepared), dead_home)),
            Some(MovePhase::SourceFenced)
        );
        let unstated = next(&restore(MovePhase::Prepared), dead_home);
        assert!(
            matches!(&unstated, Some(MoveChange::Cancel { reason, .. })
                if reason.contains("--node-is-off a")),
            "{unstated:?}"
        );
        let mut elsewhere = restore(MovePhase::Prepared);
        if let Some(restore) = elsewhere.restore.as_mut() {
            restore.home_off = Some("c".into());
        }
        assert_eq!(
            to(next(&elsewhere, dead_home)),
            Some(MovePhase::Cancelled),
            "a statement about another node says nothing about the home"
        );
        assert_eq!(
            to(next(&record(MovePhase::Prepared), dead_home)),
            Some(MovePhase::Cancelled),
            "a cold move needs its source's fence"
        );
    }

    /// #3265 review: the API admits a running app's restore once gossip
    /// can't see its home, a few seconds after it died, while this leader
    /// still calls the home up until its own down delay passes. The
    /// restore holds through that, and is cancelled only if the home is
    /// still up after the grace.
    #[test]
    fn a_restore_requested_just_after_its_home_died_holds_until_the_leader_sees_it_down() {
        let none = BTreeSet::new();
        let five_seconds_in = Context {
            waited_ms: 5_000,
            ..context(&none, 6_000)
        };
        assert_eq!(
            next(&restore_home_off(MovePhase::Requested), five_seconds_in),
            None
        );
        assert!(RESTORE_HOME_GRACE_MS > crate::bun::moves::DOWN_AFTER.as_millis() as u64);
        let later = Context {
            waited_ms: RESTORE_HOME_GRACE_MS + 1,
            ..context(&none, RESTORE_HOME_GRACE_MS + 10_000)
        };
        let change = next(&restore_home_off(MovePhase::Requested), later);
        assert!(
            matches!(&change, Some(MoveChange::Cancel { reason, .. }) if reason.contains("isn't stopped")),
            "{change:?}"
        );
    }

    /// #2115: a restore stops if the app is placed somewhere else before
    /// activation.
    #[test]
    fn a_restore_is_cancelled_when_the_app_is_placed_elsewhere_before_activation() {
        let none = BTreeSet::new();
        let elsewhere = Context {
            placed_on: Some(&*B),
            source: NodeHealth::Down,
            ..context(&none, 2_000)
        };
        assert_eq!(
            to(next(&restore_home_off(MovePhase::SourceFenced), elsewhere)),
            Some(MovePhase::Cancelled)
        );
    }

    /// #3265 review: a stopped app's restore places nothing at activation,
    /// so it waits for the target to say the restored copy is at the live
    /// path, then completes; the app stays stopped.
    #[test]
    fn a_stopped_apps_restore_completes_once_the_target_switched_the_copy_in() {
        let none = BTreeSet::new();
        let unplaced = Context {
            placed_on: None,
            app_stopped: true,
            ..context(&none, 2_000)
        };
        assert_eq!(
            next(&restore(MovePhase::ActivationAuthorised), unplaced),
            None,
            "not before the switch"
        );
        let switched = BTreeSet::from([MoveReport::Switched {
            id: MoveId(1),
            node: B.clone(),
        }]);
        let unplaced = Context {
            placed_on: None,
            app_stopped: true,
            ..context(&switched, 2_000)
        };
        assert_eq!(
            to(next(&restore(MovePhase::ActivationAuthorised), unplaced)),
            Some(MovePhase::Active)
        );
        let late = Context {
            placed_on: None,
            app_stopped: true,
            waited_ms: START_DEADLINE_MS + 1,
            ..context(&none, START_DEADLINE_MS + 10_000)
        };
        assert_eq!(
            to(next(&restore(MovePhase::ActivationAuthorised), late)),
            Some(MovePhase::RecoveryRequired)
        );
    }

    /// #2115: a target that can't unpack the archive says why by the
    /// reader's code, and the leader cancels the restore with that code.
    #[test]
    fn a_failed_archive_cancels_the_restore_with_its_code() {
        let failed = BTreeSet::from([MoveReport::RestoreFailed {
            id: MoveId(1),
            node: B.clone(),
            code: "corrupted".into(),
            reason: "its bytes hash to 00".into(),
        }]);
        let stopped = Context {
            placed_on: None,
            app_stopped: true,
            ..context(&failed, 2_000)
        };
        match next(&restore(MovePhase::SourceFenced), stopped) {
            Some(MoveChange::RestoreFailed { code, reason, .. }) => {
                assert_eq!(code, "corrupted");
                assert!(reason.contains("(corrupted)"), "{reason}");
                assert!(reason.contains("older) archive with --archive"), "{reason}");
            }
            other => panic!("expected the restore to fail: {other:?}"),
        }
        let cold = MoveRecord {
            carries_volumes: true,
            ..record(MovePhase::SourceFenced)
        };
        assert_eq!(
            to(next(&cold, context(&failed, 2_000))),
            None,
            "only a restore reads that report"
        );
    }

    /// A lease with `left_ms` to go, the home not renewing.
    fn waiting(left_ms: u64) -> LeaseCount {
        LeaseCount {
            left_ms,
            renewed: false,
        }
    }

    /// The same record with the wait for the home's lease noted to end at
    /// `until`.
    fn noted(mut record: MoveRecord, until: u64) -> MoveRecord {
        if let Some(restore) = record.restore.as_mut() {
            restore.writer_lease_until_unix_ms = Some(until);
        }
        record
    }

    /// #2115, #2114: a restore that goes on without its home's fence, on the
    /// operator's word, holds before activation while the home may still
    /// hold its writer lease. A home that's cut off rather than powered off
    /// keeps its lease for up to a minute after its last renewal and runs
    /// the app until then, so activating sooner starts a second writer.
    /// The wait is noted once on the record for `relish move status`, then
    /// the restore activates once the leader says the lease has run out.
    #[test]
    fn a_restore_on_the_operators_word_waits_out_the_homes_writer_lease() {
        let none = BTreeSet::new();
        let dead_home = |left: Option<u64>| Context {
            source: NodeHealth::Down,
            writer_lease: left.map(waiting),
            ..context(&none, 50_000)
        };
        // Its home `a` was stated off and is down, and the target holds
        // the unpacked copy.
        let record = restore_home_off(MovePhase::StateReady);
        match next(&record, dead_home(Some(42_000))) {
            Some(MoveChange::WriterLeaseWait {
                id, until_unix_ms, ..
            }) => {
                assert_eq!(id, MoveId(1));
                assert_eq!(until_unix_ms, 92_000);
            }
            other => panic!("expected the wait to be noted: {other:?}"),
        }
        assert_eq!(
            next(&noted(record.clone(), 92_000), dead_home(Some(42_000))),
            None,
            "noted once, then held"
        );
        assert_eq!(
            next(&noted(record.clone(), 90_000), dead_home(Some(41_000))),
            None,
            "a wait within a few seconds of the note isn't noted again"
        );
        assert!(
            matches!(
                next(&noted(record.clone(), 60_000), dead_home(Some(42_000))),
                Some(MoveChange::WriterLeaseWait {
                    until_unix_ms: 92_000,
                    ..
                })
            ),
            "a wait that got longer (the home renewed, or a new leader counts from its \
             takeover) is noted again"
        );
        assert_eq!(
            to(next(&noted(record.clone(), 50_000), dead_home(Some(0)))),
            Some(MovePhase::ActivationAuthorised),
            "it activates once the lease has run out"
        );
        assert_eq!(
            to(next(&record, dead_home(None))),
            Some(MovePhase::ActivationAuthorised),
            "an app with no writer lease has nothing to wait for"
        );
    }

    /// A home that fenced the replica stopped the app itself, so its
    /// restore has no lease to wait out, whatever the leader's count says.
    #[test]
    fn a_restore_whose_home_fenced_waits_for_no_lease() {
        let fenced = BTreeSet::from([MoveReport::Fenced {
            id: MoveId(1),
            epoch: 4,
            node: A.clone(),
        }]);
        let stopped = Context {
            placed_on: None,
            app_stopped: true,
            writer_lease: Some(waiting(42_000)),
            ..context(&fenced, 50_000)
        };
        assert_eq!(
            to(next(&restore(MovePhase::StateReady), stopped)),
            Some(MovePhase::ActivationAuthorised)
        );
        let cold = Context {
            writer_lease: Some(waiting(42_000)),
            ..context(&fenced, 50_000)
        };
        assert_eq!(
            to(next(&record(MovePhase::StateReady), cold)),
            Some(MovePhase::ActivationAuthorised),
            "a cold move's source always fences"
        );
    }

    /// #3335: a home that keeps renewing pushes its lease's end on every
    /// renewal, about every ten seconds. Noting each push cost one Raft
    /// entry per renewal, about 60 before the deadline cancels the
    /// restore. A renewing home's wait is noted again only once the noted
    /// end has passed: about one entry per lease.
    #[test]
    fn a_renewing_homes_wait_is_noted_about_once_a_lease_not_once_a_renewal() {
        use crate::moves::writer_lease::{RENEW_EVERY, SILENCE_BEFORE_FAILOVER};
        let none = BTreeSet::new();
        let renew_every = RENEW_EVERY.as_millis() as u64;
        let held_for = SILENCE_BEFORE_FAILOVER.as_millis() as u64;
        let mut record = restore_home_off(MovePhase::StateReady);
        let mut notes = 0;
        let mut last_renewal = 0;
        // A leader round every half second, up to the deadline.
        for now in (0..PREPARE_DEADLINE_MS).step_by(500) {
            if now - last_renewal >= renew_every {
                last_renewal = now;
            }
            let renewing = Context {
                source: NodeHealth::Down,
                writer_lease: Some(LeaseCount {
                    left_ms: (last_renewal + held_for) - now,
                    renewed: true,
                }),
                waited_ms: now,
                ..context(&none, now)
            };
            match next(&record, renewing) {
                Some(MoveChange::WriterLeaseWait { until_unix_ms, .. }) => {
                    notes += 1;
                    record = noted(record, until_unix_ms);
                }
                None => {}
                other => panic!("at {now} ms: {other:?}"),
            }
        }
        let leases = PREPARE_DEADLINE_MS / held_for;
        assert!(
            (1..=leases + 1).contains(&notes),
            "{notes} notes in {} minutes, for {leases} leases",
            PREPARE_DEADLINE_MS / 60_000
        );
    }

    /// A home that keeps renewing its lease isn't powered off, whatever
    /// the operator said: the restore never activates, and the deadline
    /// cancels it saying so.
    #[test]
    fn a_restore_whose_home_keeps_renewing_is_cancelled_and_says_why() {
        let none = BTreeSet::new();
        let renewing = Context {
            source: NodeHealth::Down,
            writer_lease: Some(LeaseCount {
                left_ms: 75_000,
                renewed: true,
            }),
            waited_ms: PREPARE_DEADLINE_MS + 1,
            ..context(&none, PREPARE_DEADLINE_MS + 10_000)
        };
        let record = noted(
            restore_home_off(MovePhase::StateReady),
            PREPARE_DEADLINE_MS + 85_000,
        );
        match next(&record, renewing) {
            Some(MoveChange::Cancel { reason, .. }) => {
                assert!(reason.contains("a's writer lease"), "{reason}");
                assert!(reason.contains("isn't powered off"), "{reason}");
            }
            other => panic!("expected a cancel: {other:?}"),
        }
    }

    /// Laptop review of #3331: the wait can also outlast the deadline with
    /// no renewal from the home, when leaders keep changing (each counts
    /// from its own takeover) or a recovered council's hold runs. The
    /// cancel says so, and to try again, rather than that the home is on.
    #[test]
    fn a_restore_whose_lease_wait_never_ends_without_renewals_says_to_retry() {
        let none = BTreeSet::new();
        let unsettled = Context {
            source: NodeHealth::Down,
            writer_lease: Some(waiting(30_000)),
            waited_ms: PREPARE_DEADLINE_MS + 1,
            ..context(&none, PREPARE_DEADLINE_MS + 10_000)
        };
        let record = noted(
            restore_home_off(MovePhase::StateReady),
            PREPARE_DEADLINE_MS + 40_000,
        );
        match next(&record, unsettled) {
            Some(MoveChange::Cancel { reason, .. }) => {
                assert!(
                    reason.contains("a's writer lease on default/web-0 couldn't be waited out"),
                    "{reason}"
                );
                assert!(reason.contains("leaders changed"), "{reason}");
                assert!(reason.contains("retry"), "{reason}");
                assert!(!reason.contains("isn't powered off"), "{reason}");
            }
            other => panic!("expected a cancel: {other:?}"),
        }
    }

    #[test]
    fn a_move_waits_for_the_target_then_the_source() {
        let none = BTreeSet::new();
        assert_eq!(
            to(next(&record(MovePhase::Requested), context(&none, 2_000))),
            None
        );
        let prepared = BTreeSet::from([MoveReport::Prepared {
            id: MoveId(1),
            node: NodeId("b".into()),
        }]);
        assert_eq!(
            to(next(
                &record(MovePhase::Requested),
                context(&prepared, 2_000)
            )),
            Some(MovePhase::Prepared)
        );
        assert_eq!(
            to(next(
                &record(MovePhase::Prepared),
                context(&prepared, 2_000)
            )),
            None
        );
    }

    /// #657 step 2 review round 2, R2S-1: an import that keeps copying for
    /// 45 minutes is committed to the record every few minutes, so a clock
    /// read from the record's `changed_at` (a new leader's, or a cap on how
    /// long a move may wait before activation) never sees it stall; and it
    /// is never cancelled while it copies.
    #[test]
    fn an_import_that_keeps_copying_for_45_minutes_stays_alive_in_the_record() {
        let mut moves = crate::moves::Moves::default();
        let mut moving = record(MovePhase::SourceFenced);
        moving.carries_volumes = true;
        moving.volumes = vec!["/data".into()];
        moves.records.insert(moving.id, moving);
        let minute = 60_000;
        let start = 1_000;
        for elapsed in 1..=45 {
            let now = start + elapsed * minute;
            let reports = BTreeSet::from([MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes: elapsed * (1 << 30),
                entries: 0,
                started_at_unix_ms: 1,
            }]);
            // The leader's own clock restarts on every bit of progress, so
            // the phase has waited at most a minute.
            let context = Context {
                waited_ms: minute,
                transfer: Some(seen(TransferStage::Copying, elapsed * (1 << 30), 0, now)),
                ..context(&reports, now)
            };
            let current = moves.records[&MoveId(1)].clone();
            match next(&current, context) {
                None => {}
                Some(change @ (MoveChange::Progress { .. } | MoveChange::Counted { .. })) => {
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
                    moves.apply(&change, &unread).unwrap();
                }
                Some(other) => panic!("minute {elapsed}: {other:?}"),
            }
            let record = &moves.records[&MoveId(1)];
            assert_eq!(record.phase, MovePhase::SourceFenced);
            assert!(
                now - record.changed_at_unix_ms <= PROGRESS_COMMIT_MS + minute,
                "minute {elapsed}: the record last changed {} ms ago",
                now - record.changed_at_unix_ms
            );
        }
        assert!(moves.records[&MoveId(1)].imported_bytes >= 40 * (1 << 30));
    }

    fn importing(bytes: u64) -> BTreeSet<MoveReport> {
        BTreeSet::from([MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes,
            entries: 0,
            started_at_unix_ms: 1,
        }])
    }

    fn carrying(phase: MovePhase) -> MoveRecord {
        let mut moving = record(phase);
        moving.carries_volumes = true;
        moving.volumes = vec!["/data".into()];
        moving
    }

    fn seen(stage: TransferStage, bytes: u64, entries: u64, grew_at: u64) -> Transfer {
        Transfer {
            stage,
            bytes,
            entries,
            attempt: 1,
            started_at_unix_ms: 1,
            hashing_started_at_unix_ms: None,
            grew_at_unix_ms: grew_at,
        }
    }

    /// #3178: the leader notes how far a move's transfer is in the record,
    /// so `relish move status` can say: at once for a stage it hasn't
    /// noted, then when the counts grew and the growth is half a minute
    /// newer than the note. Never once the copy is in.
    #[test]
    fn the_leader_notes_the_transfer_at_once_and_then_every_half_minute() {
        use crate::moves::TransferStage::{Copying, Hashed, Hashing};
        let mut moving = carrying(MovePhase::SourceFenced);
        let none = BTreeSet::new();
        let sees = |transfer: Transfer| Context {
            transfer: Some(transfer),
            ..context(&none, 200_000)
        };
        let noted = |change: Option<MoveChange>| match change {
            Some(MoveChange::Counted { transfer, .. }) => Some(transfer),
            other => panic!("{other:?}"),
        };
        let first = seen(Hashing, 1 << 30, 10, 100_000);
        assert_eq!(noted(next(&moving, sees(first))), Some(first));
        moving.transfer = Some(first);
        assert_eq!(
            next(&moving, sees(seen(Hashing, 2 << 30, 20, 129_999))),
            None,
            "grown, but under half a minute after the note"
        );
        assert_eq!(
            next(&moving, sees(seen(Hashing, 1 << 30, 10, 190_000))),
            None,
            "not grown"
        );
        let later = seen(Hashing, 2 << 30, 20, 130_000);
        assert_eq!(noted(next(&moving, sees(later))), Some(later));
        moving.transfer = Some(later);
        let built = seen(Hashed, 2 << 30, 20, 131_000);
        assert_eq!(
            noted(next(&moving, sees(built))),
            Some(built),
            "a new stage at once"
        );
        moving.transfer = Some(built);
        let in_copy = seen(Copying, 4096, 1, 140_000);
        let imported = BTreeSet::from([MoveReport::Imported {
            id: MoveId(1),
            epoch: 4,
            node: B.clone(),
        }]);
        assert_eq!(
            to(next(
                &moving,
                Context {
                    transfer: Some(in_copy),
                    ..context(&imported, 200_000)
                }
            )),
            Some(MovePhase::StateReady),
            "a copy that's in advances instead"
        );
        let bare = record(MovePhase::SourceFenced);
        assert_eq!(
            to(next(&bare, sees(seen(Hashing, 1, 1, 100_000)))),
            Some(MovePhase::StateReady),
            "a move with no volume has nothing to note"
        );
    }

    /// #3175: a copy that started again is noted at once as the next
    /// attempt, though it has counted less than the last.
    #[test]
    fn a_copy_that_starts_again_is_noted_as_the_next_attempt() {
        use crate::moves::TransferStage::Copying;
        let mut moving = carrying(MovePhase::SourceFenced);
        moving.transfer = Some(Transfer {
            started_at_unix_ms: 10,
            ..seen(Copying, 5 << 30, 40, 100_000)
        });
        let none = BTreeSet::new();
        let retry = Transfer {
            started_at_unix_ms: 20,
            ..seen(Copying, 1 << 20, 2, 101_000)
        };
        let Some(MoveChange::Counted { transfer, .. }) = next(
            &moving,
            Context {
                transfer: Some(retry),
                ..context(&none, 200_000)
            },
        ) else {
            panic!("a retry is noted at once");
        };
        assert_eq!(
            transfer,
            Transfer {
                attempt: 2,
                ..retry
            }
        );
    }

    /// #3175 review: no progress before the record notes the copy. Until
    /// then the baseline may be another attempt's, which is how a retry
    /// could look like no progress at all.
    #[test]
    fn no_progress_is_committed_before_the_copy_is_noted() {
        let mut moving = carrying(MovePhase::SourceFenced);
        let now = 1_000 + 2 * PROGRESS_COMMIT_MS;
        let copying = importing(10 << 30);
        assert_eq!(next(&moving, context(&copying, now)), None);
        moving.transfer = Some(seen(TransferStage::Hashed, 1 << 30, 3, 1_000));
        assert_eq!(next(&moving, context(&copying, now)), None);
        moving.transfer = Some(seen(TransferStage::Copying, 1, 1, 1_000));
        assert!(matches!(
            next(&moving, context(&copying, now)),
            Some(MoveChange::Progress { .. })
        ));
    }

    /// #3175 review: a new leader's watch is empty. If the source's report
    /// of its finished hash reaches it before the target's, it sees the
    /// hash, not the copy. That's the copy the record already notes, not a
    /// new attempt: no note, no attempt, the imported bytes kept.
    #[test]
    fn a_leader_change_mid_copy_doesnt_start_an_attempt() {
        use crate::moves::TransferStage::{Copying, Hashed, Hashing};
        let none = BTreeSet::new();
        let mut moving = carrying(MovePhase::SourceFenced);
        moving.transfer = Some(Transfer {
            started_at_unix_ms: 7,
            hashing_started_at_unix_ms: Some(7),
            ..seen(Hashed, 9 << 30, 90, 50_000)
        });
        // The old leader saw the copy start; it didn't see the hash.
        let copy = Transfer {
            started_at_unix_ms: 3,
            ..seen(Copying, 1 << 20, 1, 60_000)
        };
        let Some(MoveChange::Counted {
            transfer: noted, ..
        }) = next(
            &moving,
            Context {
                transfer: Some(copy),
                ..context(&none, 70_000)
            },
        )
        else {
            panic!("the copy is noted");
        };
        assert_eq!(
            noted.hashing_started_at_unix_ms,
            Some(7),
            "built on that hash"
        );
        assert_eq!(noted.attempt, 1);
        moving.transfer = Some(noted);
        // A new leader sees the same hash first.
        let new_leader = Transfer {
            started_at_unix_ms: 7,
            hashing_started_at_unix_ms: Some(7),
            ..seen(Hashed, 9 << 30, 90, 200_000)
        };
        assert_eq!(
            next(
                &moving,
                Context {
                    transfer: Some(new_leader),
                    ..context(&none, 300_000)
                }
            ),
            None
        );
        // A hash that started again is a new attempt.
        let again = Transfer {
            started_at_unix_ms: 4,
            hashing_started_at_unix_ms: Some(4),
            ..seen(Hashing, 1 << 20, 1, 200_000)
        };
        let Some(MoveChange::Counted { transfer, .. }) = next(
            &moving,
            Context {
                transfer: Some(again),
                ..context(&none, 300_000)
            },
        ) else {
            panic!("a hash that started again is noted");
        };
        assert_eq!(transfer.attempt, 2);
    }

    /// #3175: each attempt that keeps to the floor renews the record's
    /// clock, so a transfer that keeps starting again would hold the
    /// replica stopped for ever. Past five attempts the move ends.
    #[test]
    fn a_transfer_that_keeps_starting_again_is_cancelled_after_five_attempts() {
        use crate::moves::TransferStage::Copying;
        let none = BTreeSet::new();
        let mut moving = carrying(MovePhase::SourceFenced);
        moving.transfer = Some(Transfer {
            attempt: MAX_TRANSFER_ATTEMPTS,
            ..seen(Copying, 1 << 20, 2, 100_000)
        });
        assert_eq!(to(next(&moving, context(&none, 200_000))), None);
        moving.transfer = Some(Transfer {
            attempt: MAX_TRANSFER_ATTEMPTS + 1,
            ..seen(Copying, 1 << 20, 2, 100_000)
        });
        let Some(MoveChange::Cancel { reason, .. }) = next(&moving, context(&none, 200_000)) else {
            panic!("the sixth attempt ends the move");
        };
        assert_eq!(
            reason,
            "the transfer of default/web-0's volumes started again 5 times, more than the 5 \
             attempts a move allows; now the target is copying the volumes (attempt 6, from \
             zero): 1.0 MiB and 2 entries written"
        );
    }

    /// #2115 follow-up: a restore that keeps starting again is usually a
    /// store that keeps failing, so its cancel names the store and says
    /// how to try again.
    #[test]
    fn a_restore_that_keeps_starting_again_names_its_store_when_cancelled() {
        use crate::moves::TransferStage::Copying;
        let none = BTreeSet::new();
        let mut restoring = restore(MovePhase::SourceFenced);
        restoring.transfer = Some(Transfer {
            attempt: MAX_TRANSFER_ATTEMPTS + 1,
            ..seen(Copying, 1 << 20, 2, 100_000)
        });
        let stopped = Context {
            app_stopped: true,
            ..context(&none, 200_000)
        };
        let Some(MoveChange::Cancel { reason, .. }) = next(&restoring, stopped) else {
            panic!("the sixth attempt ends the restore");
        };
        assert_eq!(
            reason,
            "the restore of default/web-0's volumes from file:///backups started again 5 \
             times, more than the 5 attempts a move allows; now the target is copying the \
             volumes (attempt 6, from zero): 1.0 MiB and 2 entries written. Check that the \
             store answers, then run relish snapshot restore again"
        );
    }

    /// #3175: a retry's bytes are no progress until the record's note names
    /// its attempt; the note clears what the last attempt had imported.
    #[test]
    fn progress_counts_only_the_attempt_the_record_notes() {
        let mut moving = carrying(MovePhase::SourceFenced);
        moving.transfer = Some(seen(TransferStage::Copying, 5 << 30, 0, 1_000));
        let now = 1_000 + 2 * PROGRESS_COMMIT_MS;
        let retry = BTreeSet::from([MoveReport::Importing {
            id: MoveId(1),
            node: B.clone(),
            bytes: 10 << 30,
            entries: 0,
            started_at_unix_ms: 2,
        }]);
        assert_eq!(next(&moving, context(&retry, now)), None);
        moving.transfer = Some(Transfer {
            started_at_unix_ms: 2,
            attempt: 2,
            ..seen(TransferStage::Copying, 1 << 20, 0, 1_000)
        });
        assert!(matches!(
            next(&moving, context(&retry, now)),
            Some(MoveChange::Progress {
                started_at_unix_ms: 2,
                ..
            })
        ));
    }

    /// #3138: a few bytes every few minutes used to keep a move alive for
    /// ever, with the replica stopped. An import under the floor over a
    /// whole window is cancelled, and the reason says the numbers.
    #[test]
    fn a_trickling_import_is_cancelled_and_the_reason_says_the_numbers() {
        let reports = importing((5 << 30) + 4096);
        let trickle = Context {
            // Any growth restarts the stall clock, so that one never fires.
            waited_ms: 1_000,
            import: Some(ImportPace {
                entries: 0,
                gained_entries: 0,
                bytes: (5 << 30) + 4096,
                gained_bytes: 4096,
                over_ms: 11 * 60_000,
            }),
            ..context(&reports, 2_000_000)
        };
        let Some(MoveChange::Cancel { reason, .. }) =
            next(&carrying(MovePhase::SourceFenced), trickle)
        else {
            panic!("a trickle must cancel the move");
        };
        assert_eq!(
            reason,
            "target b wrote only 4.0 KiB and 0 entries of default/web-0's volumes in 11 minutes \
             (5.0 GiB and 0 entries so far), under the floor of 64 KiB or one entry a second"
        );
    }

    #[test]
    fn an_import_is_judged_only_over_a_whole_window_and_only_below_the_floor() {
        let pace = |gained_bytes, over_ms| ImportPace {
            entries: 0,
            gained_entries: 0,
            bytes: gained_bytes,
            gained_bytes,
            over_ms,
        };
        // A small volume, or a slow start: nothing is judged before the
        // window is up, whatever arrived.
        assert_eq!(pace(0, 0).course(), Course::Measuring);
        assert_eq!(pace(1, IMPORT_WINDOW_MS - 1).course(), Course::Measuring);
        // At the window: the floor exactly is on course, a byte less isn't.
        let floor = import_floor_bytes(IMPORT_WINDOW_MS);
        assert_eq!(floor, 64 * 1024 * 600);
        assert_eq!(pace(floor, IMPORT_WINDOW_MS).course(), Course::OnCourse);
        assert_eq!(pace(floor - 1, IMPORT_WINDOW_MS).course(), Course::TooSlow);
        // A longer stretch owes more: the floor is a rate, not an amount.
        let hour = 6 * IMPORT_WINDOW_MS;
        assert_eq!(pace(floor, hour).course(), Course::TooSlow);
        assert_eq!(
            pace(import_floor_bytes(hour), hour).course(),
            Course::OnCourse
        );
        // No arithmetic here can overflow: the floor saturates.
        assert_eq!(import_floor_bytes(u64::MAX), u64::MAX);
        assert_eq!(pace(u64::MAX - 1, u64::MAX).course(), Course::TooSlow);
        assert_eq!(pace(u64::MAX, u64::MAX).course(), Course::OnCourse);
    }

    #[test]
    fn an_import_at_the_floor_or_still_being_measured_is_not_cancelled() {
        let reports = importing(1 << 30);
        for (gained_bytes, over_ms) in [
            (import_floor_bytes(IMPORT_WINDOW_MS), IMPORT_WINDOW_MS),
            (0, IMPORT_WINDOW_MS - 1),
            (1 << 30, 60_000),
        ] {
            let paced = Context {
                waited_ms: 1_000,
                import: Some(ImportPace {
                    entries: 0,
                    gained_entries: 0,
                    bytes: 1 << 30,
                    gained_bytes,
                    over_ms,
                }),
                ..context(&reports, 2_000)
            };
            assert_eq!(
                next(&carrying(MovePhase::SourceFenced), paced),
                None,
                "{gained_bytes} bytes over {over_ms} ms"
            );
        }
    }

    /// The floor belongs to the import alone: a pace this leader measured
    /// earlier never cancels a move outside `SourceFenced`, one that
    /// carries no volume, or one whose copy is already in; and after
    /// activation nothing is ever cancelled.
    #[test]
    fn a_slow_pace_cancels_only_a_running_import() {
        let slow = Some(ImportPace {
            entries: 0,
            gained_entries: 0,
            bytes: 10,
            gained_bytes: 10,
            over_ms: 2 * IMPORT_WINDOW_MS,
        });
        let reports = importing(10);
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::StateReady,
        ] {
            let paced = Context {
                import: slow,
                ..context(&reports, 2_000)
            };
            assert_ne!(
                to(next(&carrying(phase), paced)),
                Some(MovePhase::Cancelled),
                "{phase}"
            );
        }
        for phase in [
            MovePhase::ActivationAuthorised,
            MovePhase::Active,
            MovePhase::SourceIndependent,
            MovePhase::RecoveryRequired,
        ] {
            let paced = Context {
                import: slow,
                ..activated(&reports, 2_000)
            };
            let change = next(&carrying(phase), paced);
            assert!(
                !matches!(change, Some(MoveChange::Cancel { .. })),
                "{phase}: {change:?}"
            );
            assert_ne!(to(change), Some(MovePhase::RecoveryRequired), "{phase}");
        }
        let paced = Context {
            import: slow,
            ..context(&reports, 2_000)
        };
        assert_eq!(
            next(&record(MovePhase::SourceFenced), paced).and_then(|change| to(Some(change))),
            Some(MovePhase::StateReady),
            "no volume, no import"
        );
        let mut done = importing(10);
        done.insert(MoveReport::Imported {
            id: MoveId(1),
            epoch: 4,
            node: NodeId("b".into()),
        });
        let paced = Context {
            import: slow,
            ..context(&done, 2_000)
        };
        assert_eq!(
            to(next(&carrying(MovePhase::SourceFenced), paced)),
            Some(MovePhase::StateReady),
            "the copy is in"
        );
    }

    fn hashing_pace(gained_bytes: u64, gained_entries: u64, over_ms: u64) -> HashingPace {
        HashingPace {
            bytes: gained_bytes.saturating_add(5 << 30),
            entries: gained_entries.saturating_add(340),
            gained_bytes,
            gained_entries,
            over_ms,
            done: false,
            kept_pace_ms_ago: None,
            finished_ms_ago: None,
        }
    }

    /// The hashing is held to the same floor, with each entry counting for
    /// a second's worth of bytes: a volume of tiny files is all entries.
    #[test]
    fn hashing_is_judged_by_its_bytes_and_its_entries_together() {
        let floor = import_floor_bytes(IMPORT_WINDOW_MS);
        assert_eq!(
            hashing_pace(0, 0, IMPORT_WINDOW_MS - 1).course(),
            Course::Measuring
        );
        assert_eq!(
            hashing_pace(floor, 0, IMPORT_WINDOW_MS).course(),
            Course::OnCourse
        );
        assert_eq!(
            hashing_pace(floor - 1, 0, IMPORT_WINDOW_MS).course(),
            Course::TooSlow
        );
        // One entry a second, and not a byte: on course.
        assert_eq!(
            hashing_pace(0, 600, IMPORT_WINDOW_MS).course(),
            Course::OnCourse
        );
        assert_eq!(
            hashing_pace(0, 599, IMPORT_WINDOW_MS).course(),
            Course::TooSlow
        );
        // They add up.
        assert_eq!(
            hashing_pace(ENTRY_BYTES, 599, IMPORT_WINDOW_MS).course(),
            Course::OnCourse
        );
        assert_eq!(
            hashing_pace(u64::MAX, u64::MAX, u64::MAX).course(),
            Course::OnCourse,
            "nothing overflows"
        );
    }

    /// A source whose hashing is under the floor over a whole window is
    /// cancelled, and the reason says it was hashing and gives the numbers.
    #[test]
    fn a_trickling_hash_is_cancelled_and_the_reason_says_hashing() {
        let reports = importing(0);
        let trickle = Context {
            waited_ms: 1_000,
            hashing: Some(hashing_pace(4096, 1, 11 * 60_000)),
            ..context(&reports, 2_000_000)
        };
        let Some(MoveChange::Cancel { reason, .. }) =
            next(&carrying(MovePhase::SourceFenced), trickle)
        else {
            panic!("a trickling hash must cancel the move");
        };
        assert_eq!(
            reason,
            "source a hashed only 4.0 KiB and 1 entry of default/web-0's volumes in 11 minutes \
             (5.0 GiB and 341 entries so far), under the floor of 64 KiB or one entry a second; \
             the copy to b hadn't started"
        );
    }

    /// The hashing's floor belongs to the hashing alone: not once the
    /// source says its manifests are built, not once the target has
    /// written a byte (the copy's own pace is judged then), and never
    /// outside a running import.
    #[test]
    fn a_slow_hash_cancels_only_while_the_source_hashes() {
        let slow = hashing_pace(10, 1, 2 * IMPORT_WINDOW_MS);
        let reports = importing(0);
        let built = Context {
            waited_ms: 1_000,
            hashing: Some(HashingPace { done: true, ..slow }),
            ..context(&reports, 2_000)
        };
        assert_eq!(next(&carrying(MovePhase::SourceFenced), built), None);
        let copying = Context {
            waited_ms: 1_000,
            hashing: Some(slow),
            import: Some(ImportPace {
                entries: 0,
                gained_entries: 0,
                bytes: 1 << 20,
                gained_bytes: 0,
                over_ms: 0,
            }),
            ..context(&reports, 2_000)
        };
        assert_eq!(next(&carrying(MovePhase::SourceFenced), copying), None);
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::StateReady,
        ] {
            let paced = Context {
                hashing: Some(slow),
                ..context(&reports, 2_000)
            };
            assert_ne!(
                to(next(&carrying(phase), paced)),
                Some(MovePhase::Cancelled),
                "{phase}"
            );
        }
        for phase in [
            MovePhase::ActivationAuthorised,
            MovePhase::Active,
            MovePhase::SourceIndependent,
            MovePhase::RecoveryRequired,
        ] {
            let paced = Context {
                hashing: Some(slow),
                ..activated(&reports, 2_000)
            };
            let change = next(&carrying(phase), paced);
            assert!(
                !matches!(change, Some(MoveChange::Cancel { .. })),
                "{phase}: {change:?}"
            );
        }
        let mut done = importing(0);
        done.insert(MoveReport::Imported {
            id: MoveId(1),
            epoch: 4,
            node: NodeId("b".into()),
        });
        let paced = Context {
            hashing: Some(slow),
            ..context(&done, 2_000)
        };
        assert_eq!(
            to(next(&carrying(MovePhase::SourceFenced), paced)),
            Some(MovePhase::StateReady),
            "the copy is in"
        );
    }

    /// A stall while the source hashes says so; a stall at any other time
    /// keeps the reason it had.
    #[test]
    fn a_stall_says_hashing_only_while_the_source_hashes() {
        let reports = importing(0);
        let late = 1_000 + PREPARE_DEADLINE_MS + 1;
        let reason = |context: Context<'_>| match next(&carrying(MovePhase::SourceFenced), context)
        {
            Some(MoveChange::Cancel { reason, .. }) => reason,
            other => panic!("{other:?}"),
        };
        let measuring = hashing_pace(0, 0, 0);
        assert_eq!(
            reason(Context {
                hashing: Some(measuring),
                ..context(&reports, late)
            }),
            "source a was still hashing default/web-0's volumes and hashed nothing more for 10 \
             minutes (5.0 GiB and 340 entries so far); the copy to b hadn't started"
        );
        let plain = "it stayed source-fenced within 10 minutes";
        assert_eq!(
            reason(context(&reports, late)),
            plain,
            "no hashing heard of"
        );
        assert_eq!(
            reason(Context {
                hashing: Some(HashingPace {
                    done: true,
                    ..measuring
                }),
                ..context(&reports, late)
            }),
            plain,
            "the manifests were built"
        );
        assert_eq!(
            reason(Context {
                hashing: Some(measuring),
                import: Some(ImportPace {
                    entries: 0,
                    gained_entries: 0,
                    bytes: 4096,
                    gained_bytes: 0,
                    over_ms: 0,
                }),
                ..context(&reports, late)
            }),
            plain,
            "the copy had begun"
        );
    }

    /// #3138: the record-clock cap (#3099) reads `changed_at`, and nothing
    /// moved it while the source hashed. The leader commits `Alive` for a
    /// stretch of hashing it measured on course, carrying the moment the
    /// stretch ended; never for one it hasn't measured, never twice for the
    /// same stretch, and never once the hashing is over.
    #[test]
    fn a_hash_measured_on_course_is_committed_alive_once_for_each_stretch() {
        let reports = importing(0);
        let moving = carrying(MovePhase::SourceFenced);
        let now = 1_000 + 11 * 60_000;
        let kept = |ms_ago| HashingPace {
            kept_pace_ms_ago: ms_ago,
            ..hashing_pace(0, 0, 0)
        };
        let planned = |moving: &MoveRecord, pace: HashingPace, now: u64| {
            next(
                moving,
                Context {
                    waited_ms: 1_000,
                    hashing: Some(pace),
                    ..context(&reports, now)
                },
            )
        };
        assert_eq!(planned(&moving, kept(None), now), None, "nothing measured");
        assert_eq!(
            planned(&moving, kept(Some(0)), now),
            Some(MoveChange::Alive {
                id: MoveId(1),
                epoch: 4,
                at_unix_ms: now,
            })
        );
        assert_eq!(
            planned(&moving, kept(Some(60_000)), now),
            Some(MoveChange::Alive {
                id: MoveId(1),
                epoch: 4,
                at_unix_ms: now - 60_000,
            }),
            "the moment the stretch ended, not the moment of the commit"
        );
        // The stretch must have ended a commit interval after the record
        // last changed: the same stretch is never committed twice, and a
        // millisecond of drift between two clocks commits nothing.
        let mut noted = moving.clone();
        noted.changed_at_unix_ms = now;
        assert_eq!(planned(&noted, kept(Some(0)), now), None);
        assert_eq!(planned(&noted, kept(Some(1_000)), now + 1_003), None);
        assert_eq!(
            planned(
                &noted,
                kept(Some(PROGRESS_COMMIT_MS)),
                now + 2 * PROGRESS_COMMIT_MS - 1
            ),
            None,
            "a millisecond short of the interval"
        );
        assert_eq!(
            planned(&noted, kept(Some(0)), now + PROGRESS_COMMIT_MS),
            Some(MoveChange::Alive {
                id: MoveId(1),
                epoch: 4,
                at_unix_ms: now + PROGRESS_COMMIT_MS,
            })
        );
        // A stretch from before the record's clock proves nothing new, and
        // one longer ago than the clock reaches back doesn't underflow.
        assert_eq!(planned(&noted, kept(Some(5 * 60_000)), now), None);
        assert_eq!(planned(&moving, kept(Some(u64::MAX)), now), None);
        // The copy has begun: its bytes move the clock, as `Progress`.
        let copying = Context {
            waited_ms: 1_000,
            hashing: Some(kept(Some(0))),
            import: Some(ImportPace {
                entries: 0,
                gained_entries: 0,
                bytes: 1 << 20,
                gained_bytes: 0,
                over_ms: 0,
            }),
            ..context(&reports, now)
        };
        assert_eq!(next(&moving, copying), None);
        // Under the floor is a cancel, whatever kept pace before.
        let slow = HashingPace {
            kept_pace_ms_ago: Some(0),
            ..hashing_pace(10, 1, 2 * IMPORT_WINDOW_MS)
        };
        assert_eq!(
            to(planned(&moving, slow, now)),
            Some(MovePhase::Cancelled),
            "a trickle"
        );
        // A stall is a cancel too: nothing grew for the whole deadline.
        let stalled = Context {
            waited_ms: PREPARE_DEADLINE_MS + 1,
            hashing: Some(kept(Some(0))),
            ..context(&reports, now)
        };
        assert_eq!(to(next(&moving, stalled)), Some(MovePhase::Cancelled));
        // And only a move whose volumes are copying.
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::StateReady,
        ] {
            let change = planned(&carrying(phase), kept(Some(0)), now);
            assert!(
                !matches!(change, Some(MoveChange::Alive { .. })),
                "{phase}: {change:?}"
            );
        }
        let change = planned(&record(MovePhase::SourceFenced), kept(Some(0)), now);
        assert_eq!(to(change), Some(MovePhase::StateReady), "no volume");
    }

    /// #3138: when this leader sees the hashing end, it commits `Alive`
    /// once more, so the copy's first `Progress` owes the floor's share
    /// from the end of the hashing, not from the last stretch (or the
    /// fence). Once: the commit moves the record's clock to that moment,
    /// and a leader that never saw the hashing unfinished has no moment.
    #[test]
    fn the_end_of_the_hashing_is_committed_alive_once() {
        let reports = importing(0);
        // The last stretch of a 40-minute hash was committed ten minutes
        // before it ended.
        let now = 1_000 + 40 * 60_000;
        let mut moving = carrying(MovePhase::SourceFenced);
        moving.changed_at_unix_ms = now - 10 * 60_000;
        let ended = |ms_ago| HashingPace {
            done: true,
            finished_ms_ago: ms_ago,
            ..hashing_pace(0, 0, 0)
        };
        let planned = |moving: &MoveRecord, pace: HashingPace, now: u64| {
            next(
                moving,
                Context {
                    waited_ms: 1_000,
                    hashing: Some(pace),
                    ..context(&reports, now)
                },
            )
        };
        assert_eq!(
            planned(&moving, ended(Some(0)), now),
            Some(MoveChange::Alive {
                id: MoveId(1),
                epoch: 4,
                at_unix_ms: now,
            })
        );
        assert_eq!(
            planned(&moving, ended(None), now),
            None,
            "a new leader, whose first sight was of a finished hash"
        );
        // Applied, the same end is never committed again, whatever the
        // two clocks' rounding does on the next rounds.
        let mut noted = moving.clone();
        noted.changed_at_unix_ms = now;
        for (ms_ago, later) in [(0, 0), (1_000, 1_000), (1_000, 1_007), (59_000, 60_000)] {
            assert_eq!(
                planned(&noted, ended(Some(ms_ago)), now + later),
                None,
                "{ms_ago} ms ago at +{later} ms"
            );
        }
        // An end within the interval of the record's last change adds
        // nothing worth a Raft entry; one just past it does.
        let mut recent = moving.clone();
        recent.changed_at_unix_ms = now - HASHED_COMMIT_MS + 1;
        assert_eq!(planned(&recent, ended(Some(0)), now), None);
        recent.changed_at_unix_ms = now - HASHED_COMMIT_MS;
        assert!(planned(&recent, ended(Some(0)), now).is_some());
        // Not once the target has written a byte, and not on a stall.
        let copying = Context {
            waited_ms: 1_000,
            hashing: Some(ended(Some(0))),
            import: Some(ImportPace {
                entries: 0,
                gained_entries: 0,
                bytes: 1 << 20,
                gained_bytes: 0,
                over_ms: 0,
            }),
            ..context(&reports, now)
        };
        assert_eq!(next(&moving, copying), None);
        let stalled = Context {
            waited_ms: PREPARE_DEADLINE_MS + 1,
            hashing: Some(ended(Some(0))),
            ..context(&reports, now)
        };
        assert_eq!(to(next(&moving, stalled)), Some(MovePhase::Cancelled));
    }

    /// The cap still ends a hash no leader has measured for a whole window
    /// (#3099): a leader that keeps changing has nothing to commit.
    #[test]
    fn a_hash_no_leader_measured_is_still_ended_by_the_records_clock() {
        let reports = importing(0);
        let moving = carrying(MovePhase::SourceFenced);
        let flapped = |now| Context {
            waited_ms: 60_000,
            hashing: Some(hashing_pace(1 << 30, 100, 60_000)),
            ..context(&reports, now)
        };
        let cap = 1_000 + RECORD_CLOCK_MARGIN * PREPARE_DEADLINE_MS;
        assert_eq!(next(&moving, flapped(cap + 2)), None);
        let Some(MoveChange::Cancel { reason, .. }) = next(&moving, flapped(cap + 3)) else {
            panic!("the cap must end it");
        };
        assert_eq!(reason, "it stayed source-fenced within 10 minutes");
    }

    /// #3138: the record's clock is what a new leader (and any cap read
    /// from the record) sees. A trickle must not keep it fresh: progress is
    /// committed only when the import has kept to the floor since the last
    /// commit.
    #[test]
    fn a_trickle_does_not_refresh_the_records_clock() {
        let mut moving = carrying(MovePhase::SourceFenced);
        moving.imported_bytes = 1 << 30;
        moving.transfer = Some(seen(TransferStage::Copying, 1 << 30, 0, 1_000));
        let now = 1_000 + PROGRESS_COMMIT_MS;
        let share = import_floor_bytes(PROGRESS_COMMIT_MS);
        let trickle = importing((1 << 30) + share - 1);
        assert_eq!(next(&moving, context(&trickle, now)), None);
        // Nor however long the leader waits: the share grows with the time.
        let later = 1_000 + 3 * PROGRESS_COMMIT_MS;
        assert_eq!(
            next(
                &moving,
                Context {
                    waited_ms: 1_000,
                    ..context(&importing((1 << 30) + 3 * share - 1), later)
                }
            ),
            None
        );
        let on_course = importing((1 << 30) + share);
        assert_eq!(
            next(&moving, context(&on_course, now)),
            Some(MoveChange::Progress {
                id: MoveId(1),
                epoch: 4,
                bytes: (1 << 30) + share,
                entries: 0,
                at_unix_ms: now,
                started_at_unix_ms: 1,
            })
        );
    }

    #[test]
    fn progress_is_not_committed_once_the_copy_is_in_or_when_it_stalls() {
        let mut moving = record(MovePhase::SourceFenced);
        moving.carries_volumes = true;
        moving.imported_bytes = 100;
        let now = 1_000 + PROGRESS_COMMIT_MS;
        let stalled = BTreeSet::from([MoveReport::Importing {
            id: MoveId(1),
            node: NodeId("b".into()),
            bytes: 100,
            entries: 0,
            started_at_unix_ms: 1,
        }]);
        assert_eq!(next(&moving, context(&stalled, now)), None);
        let done = BTreeSet::from([
            MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes: 200,
                entries: 0,
                started_at_unix_ms: 1,
            },
            MoveReport::Imported {
                id: MoveId(1),
                epoch: 4,
                node: NodeId("b".into()),
            },
        ]);
        assert_eq!(
            to(next(&moving, context(&done, now))),
            Some(MovePhase::StateReady)
        );
    }

    /// #657 step 2 review round 2 (S2-1, S2-4): a node that can't carry
    /// the move's volumes (a source whose volume isn't a plain directory, or
    /// that won't serve without node certificates; a target on Btrfs) says
    /// so before the source stops, and the move is cancelled at once, not
    /// after a stop and a deadline.
    #[test]
    fn a_node_that_refuses_before_the_stop_cancels_the_move() {
        let refused = |node: &str| {
            BTreeSet::from([MoveReport::Refused {
                id: MoveId(1),
                node: NodeId(node.into()),
                reason: "its volume /data isn't a plain directory".into(),
            }])
        };
        // A target can also find out only once the source has stopped (a
        // volume whose files can't fit its size, review T5): the move is
        // still cancelled before activation, and the source runs it again.
        for phase in [
            MovePhase::Requested,
            MovePhase::Prepared,
            MovePhase::SourceFenced,
            MovePhase::StateReady,
        ] {
            for node in ["a", "b"] {
                let reports = refused(node);
                let change = next(&record(phase), context(&reports, 2_000));
                assert_eq!(
                    to(change.clone()),
                    Some(MovePhase::Cancelled),
                    "{phase} {node}"
                );
                let Some(MoveChange::Cancel { reason, .. }) = change else {
                    unreachable!()
                };
                assert!(reason.contains("plain directory"), "{reason}");
            }
        }
        let other_node = refused("c");
        assert_eq!(
            to(next(
                &record(MovePhase::Requested),
                context(&other_node, 2_000)
            )),
            None,
            "only the move's own nodes can refuse it"
        );
    }

    #[test]
    fn only_the_source_fencing_at_the_moves_epoch_lets_it_on() {
        let wrong_epoch = BTreeSet::from([MoveReport::Fenced {
            id: MoveId(1),
            epoch: 3,
            node: NodeId("a".into()),
        }]);
        assert_eq!(
            to(next(
                &record(MovePhase::Prepared),
                context(&wrong_epoch, 2_000)
            )),
            None
        );
        let wrong_node = BTreeSet::from([MoveReport::Fenced {
            id: MoveId(1),
            epoch: 4,
            node: NodeId("b".into()),
        }]);
        assert_eq!(
            to(next(
                &record(MovePhase::Prepared),
                context(&wrong_node, 2_000)
            )),
            None
        );
        let fenced = BTreeSet::from([MoveReport::Fenced {
            id: MoveId(1),
            epoch: 4,
            node: NodeId("a".into()),
        }]);
        assert_eq!(
            to(next(&record(MovePhase::Prepared), context(&fenced, 2_000))),
            Some(MovePhase::SourceFenced)
        );
    }

    #[test]
    fn a_new_spec_before_activation_cancels_the_move() {
        let none = BTreeSet::new();
        let changed = Context {
            spec_fingerprint: Some("v2"),
            ..context(&none, 2_000)
        };
        assert_eq!(
            to(next(&record(MovePhase::StateReady), changed)),
            Some(MovePhase::Cancelled)
        );
        // After activation a new spec is an ordinary deploy on the target.
        let changed = Context {
            spec_fingerprint: Some("v2"),
            ..activated(&none, 2_000)
        };
        assert_eq!(
            to(next(&record(MovePhase::Active), changed)),
            Some(MovePhase::SourceIndependent)
        );
    }

    #[test]
    fn a_stuck_move_is_cancelled_before_activation_and_held_after() {
        let none = BTreeSet::new();
        let late = 1_000 + PREPARE_DEADLINE_MS + 1;
        assert_eq!(
            to(next(&record(MovePhase::Prepared), context(&none, late))),
            Some(MovePhase::Cancelled)
        );
        let late = 1_000 + START_DEADLINE_MS + 1;
        assert_eq!(
            to(next(
                &record(MovePhase::ActivationAuthorised),
                activated(&none, late)
            )),
            Some(MovePhase::RecoveryRequired),
            "never cancelled: the target's copy may be running"
        );
    }

    #[test]
    fn a_replica_stopped_before_activation_cancels_the_move() {
        let none = BTreeSet::new();
        let gone = Context {
            placed_on: None,
            ..context(&none, 2_000)
        };
        assert_eq!(
            to(next(&record(MovePhase::StateReady), gone)),
            Some(MovePhase::Cancelled)
        );
    }

    #[test]
    fn a_replica_stopped_after_activation_lets_the_move_finish() {
        let none = BTreeSet::new();
        let gone = Context {
            placed_on: None,
            ..context(&none, 2_000)
        };
        for (from, onto) in [
            (MovePhase::ActivationAuthorised, MovePhase::Active),
            (MovePhase::Active, MovePhase::SourceIndependent),
            (MovePhase::SourceIndependent, MovePhase::Completed),
        ] {
            assert_eq!(to(next(&record(from), gone)), Some(onto));
        }
    }

    #[test]
    fn a_start_that_failed_still_counts_as_possibly_active() {
        // The target reports `Started` once it has tried, whatever the
        // runtime answered; the leader never takes that back.
        let started = BTreeSet::from([MoveReport::Started {
            id: MoveId(1),
            epoch: 5,
            node: NodeId("b".into()),
        }]);
        assert_eq!(
            to(next(
                &record(MovePhase::ActivationAuthorised),
                activated(&started, 2_000)
            )),
            Some(MovePhase::Active)
        );
    }

    fn released(change: Option<MoveChange>) -> bool {
        matches!(change, Some(MoveChange::Resolve { .. }))
    }

    #[test]
    fn a_target_that_is_down_cordoned_or_retired_before_activation_cancels() {
        let none = BTreeSet::new();
        for health in [NodeHealth::Down, NodeHealth::Cordoned, NodeHealth::Retired] {
            let ctx = Context {
                target: health,
                ..context(&none, 2_000)
            };
            assert_eq!(
                to(next(&record(MovePhase::StateReady), ctx)),
                Some(MovePhase::Cancelled),
                "{health:?}"
            );
        }
    }

    #[test]
    fn a_source_that_dies_before_it_fences_cancels_at_once() {
        let none = BTreeSet::new();
        let dead = Context {
            source: NodeHealth::Down,
            ..context(&none, 2_000)
        };
        assert_eq!(
            to(next(&record(MovePhase::Prepared), dead)),
            Some(MovePhase::Cancelled)
        );
        // Once it has fenced, its death changes nothing: the move goes on.
        let fenced = BTreeSet::from([MoveReport::Fenced {
            id: MoveId(1),
            epoch: 4,
            node: NodeId("a".into()),
        }]);
        let dead = Context {
            source: NodeHealth::Down,
            ..context(&fenced, 2_000)
        };
        assert_eq!(
            to(next(&record(MovePhase::Prepared), dead)),
            Some(MovePhase::SourceFenced)
        );
    }

    #[test]
    fn a_target_lost_after_activation_releases_the_replica() {
        let none = BTreeSet::new();
        for phase in [
            MovePhase::ActivationAuthorised,
            MovePhase::Active,
            MovePhase::SourceIndependent,
            MovePhase::RecoveryRequired,
        ] {
            for health in [NodeHealth::Down, NodeHealth::Retired] {
                let ctx = Context {
                    target: health,
                    ..activated(&none, 2_000)
                };
                assert!(released(next(&record(phase), ctx)), "{phase} {health:?}");
            }
            // A cordoned target keeps it: a drain moves it on from there.
            let cordoned = Context {
                target: NodeHealth::Cordoned,
                ..activated(&none, 2_000)
            };
            assert!(!released(next(&record(phase), cordoned)), "{phase}");
        }
    }

    #[test]
    fn a_replica_that_never_turns_healthy_is_held_for_recovery() {
        let none = BTreeSet::new();
        let late = 1_000 + HEALTHY_DEADLINE_MS + 1;
        assert_eq!(
            to(next(
                &record(MovePhase::SourceIndependent),
                activated(&none, late)
            )),
            Some(MovePhase::RecoveryRequired)
        );
        assert_eq!(
            to(next(
                &record(MovePhase::SourceIndependent),
                activated(&none, 2_000)
            )),
            None
        );
    }

    #[test]
    fn deadlines_run_from_this_leaders_own_watch_not_the_records_clock() {
        // A record stamped well in the past by another leader's clock (or
        // this leader's clock runs ahead), but this leader has only just
        // started watching it: within the margin, nothing happens.
        let none = BTreeSet::new();
        let mut old = record(MovePhase::Prepared);
        old.changed_at_unix_ms = 0;
        let fresh = Context {
            waited_ms: 10,
            ..context(&none, RECORD_CLOCK_MARGIN * PREPARE_DEADLINE_MS)
        };
        assert_eq!(to(next(&old, fresh)), None);
    }

    #[test]
    fn a_move_carrying_volumes_activates_only_once_the_target_has_its_copy() {
        let mut moving = record(MovePhase::SourceFenced);
        moving.carries_volumes = true;
        let none = BTreeSet::new();
        assert_eq!(to(next(&moving, context(&none, 2_000))), None);
        let wrong_epoch = BTreeSet::from([MoveReport::Imported {
            id: MoveId(1),
            epoch: 3,
            node: NodeId("b".into()),
        }]);
        assert_eq!(to(next(&moving, context(&wrong_epoch, 2_000))), None);
        let imported = BTreeSet::from([MoveReport::Imported {
            id: MoveId(1),
            epoch: 4,
            node: NodeId("b".into()),
        }]);
        assert_eq!(
            to(next(&moving, context(&imported, 2_000))),
            Some(MovePhase::StateReady)
        );
    }

    /// #3099 (R2-4): leadership that changes faster than the deadline
    /// restarts every leader's own clock, so the record's age caps it.
    #[test]
    fn a_stuck_move_cancels_by_the_records_clock_when_leaders_keep_changing() {
        let none = BTreeSet::new();
        let mut stuck = record(MovePhase::Prepared);
        stuck.changed_at_unix_ms = 0;
        let flapped = Context {
            waited_ms: 60_000,
            ..context(&none, RECORD_CLOCK_MARGIN * PREPARE_DEADLINE_MS + 3)
        };
        assert_eq!(to(next(&stuck, flapped)), Some(MovePhase::Cancelled));
        // After activation the record's clock never forces a hold: the
        // move ends there only on this leader's own watch.
        let mut activated_long_ago = record(MovePhase::SourceIndependent);
        activated_long_ago.changed_at_unix_ms = 0;
        let flapped = Context {
            waited_ms: 60_000,
            ..activated(&none, 10 * RECORD_CLOCK_MARGIN * HEALTHY_DEADLINE_MS)
        };
        assert_eq!(to(next(&activated_long_ago, flapped)), None);
    }
}
