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
//! (#3099).

use std::collections::BTreeSet;

use super::node::MoveReport;
use super::types::{MoveChange, MovePhase, MoveRecord};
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

/// The slowest a volume import may run, in bytes a second, measured over
/// [`IMPORT_WINDOW_MS`] or longer (#3138). The replica is stopped for as
/// long as its volumes copy, so an import that only trickles must end:
/// before this floor, a few bytes every few minutes kept a move alive for
/// ever. 64 KiB a second is far below any link or disk that works: a
/// 100 Mbit link carries about 180 times as much, a 10 Mbit one 18 times,
/// and the slowest eMMC writes megabytes a second. It is low on purpose,
/// because the copy syncs every file, and a volume of many small files
/// moves few bytes a second on a healthy node. At the floor, a gibibyte
/// takes about four and a half hours.
// TODO(#3176): the copy counts bytes alone, so a healthy volume of tiny
// files on a disk that syncs slowly can fall under the floor; count its
// files too, as the hashing counts entries.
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
/// written the last time its count grew, and how much of that came in
/// since the leader's last mark. The leader marks at the import's first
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
    /// How many of them it wrote since the mark.
    pub gained_bytes: u64,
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
/// source's hashing is held to the floor, in bytes: a second's worth, so a
/// source that describes one entry a second keeps to the floor whatever
/// the files hold. Hashing a volume of many tiny files is all opens and
/// seeks and hardly any bytes; counting bytes alone would call a healthy
/// disk slow.
pub const HASHING_ENTRY_BYTES: u64 = IMPORT_FLOOR_BYTES_PER_SECOND;

/// Judge a stretch of `over_ms` in which `gained_bytes` arrived and
/// `gained_entries` were described. An import gains no entries.
pub fn course_over(gained_bytes: u64, gained_entries: u64, over_ms: u64) -> Course {
    let gained = gained_bytes.saturating_add(gained_entries.saturating_mul(HASHING_ENTRY_BYTES));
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
        course_over(self.gained_bytes, 0, self.over_ms)
    }
}

/// The pace of a source's hashing as this leader has measured it, from its
/// first sight of the hashing: the counts at their last growth, and what
/// was gained since the leader's last mark. Judged like an import, with
/// each entry counting for [`HASHING_ENTRY_BYTES`].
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
}

/// The progress to commit for a move whose target is importing its volumes:
/// the record unchanged for [`PROGRESS_COMMIT_MS`], and enough more bytes
/// than it holds to have kept to the floor since. A trickle is never
/// committed, so it never moves the record's clock (#3138). Not once the
/// copy is in: the move advances then.
fn progress_due(record: &MoveRecord, context: &Context<'_>) -> Option<MoveChange> {
    if record.phase != MovePhase::SourceFenced || !record.carries_volumes {
        return None;
    }
    let mut bytes = None;
    for report in context.reports {
        match report {
            MoveReport::Imported { id, node, .. } if *id == record.id && *node == record.target => {
                return None;
            }
            MoveReport::Importing {
                id,
                node,
                bytes: written,
            } if *id == record.id && *node == record.target => {
                bytes = bytes.max(Some(*written));
            }
            _ => {}
        }
    }
    let bytes = bytes.filter(|bytes| *bytes > record.imported_bytes)?;
    let unchanged_ms = context
        .now_unix_ms
        .saturating_sub(record.changed_at_unix_ms);
    (unchanged_ms >= PROGRESS_COMMIT_MS
        && bytes - record.imported_bytes >= import_floor_bytes(unchanged_ms))
    .then_some(MoveChange::Progress {
        id: record.id,
        epoch: record.epoch,
        bytes,
        at_unix_ms: context.now_unix_ms,
    })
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

/// "1 entry", "340 entries".
fn entries(count: u64) -> String {
    if count == 1 {
        "1 entry".to_string()
    } else {
        format!("{count} entries")
    }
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
        if context.placed_on != Some(&record.source) {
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
        if matches!(context.source, NodeHealth::Down | NodeHealth::Retired) && !fenced {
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
        }
        if let Some(pace) = too_slow(record, &context) {
            return Some(cancel(format!(
                "target {} wrote only {} of {}'s volumes in {} minutes ({} so far), under the \
                 floor of {} KiB a second",
                record.target,
                format_bytes(pace.gained_bytes),
                record.replica,
                pace.over_ms / 60_000,
                format_bytes(pace.bytes),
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
        // A leader that keeps changing restarts `waited` each time; the
        // record's age, with a margin for skew, bounds it.
        let record_age = context
            .now_unix_ms
            .saturating_sub(record.changed_at_unix_ms);
        // Step 2 commits an import's progress to the record, which moves
        // `changed_at` on: a long import that keeps progressing never
        // reaches this.
        if waited > PREPARE_DEADLINE_MS || record_age / RECORD_CLOCK_MARGIN > PREPARE_DEADLINE_MS {
            let why = match record.phase {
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
    } else {
        // After activation the replica is the target's. If a stop or a
        // scale-in has since taken it away, the target retires it the
        // ordinary way, and there's nothing left to wait for.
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
        MovePhase::Prepared => seen(MoveReport::Fenced {
            id: record.id,
            epoch: record.epoch,
            node: record.source.clone(),
        })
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
        MovePhase::StateReady => Some(advance(MovePhase::ActivationAuthorised)),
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
            sized_volumes: false,
            reason: None,
            stopped_in: None,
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
            MoveChange::Cancel { .. } => Some(MovePhase::Cancelled),
            MoveChange::RecoveryRequired { .. } => Some(MovePhase::RecoveryRequired),
            MoveChange::Resolve { .. } => Some(MovePhase::Released),
            MoveChange::Request { .. } | MoveChange::Progress { .. } => None,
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
            }]);
            // The leader's own clock restarts on every bit of progress, so
            // the phase has waited at most a minute.
            let context = Context {
                waited_ms: minute,
                ..context(&reports, now)
            };
            let current = moves.records[&MoveId(1)].clone();
            match next(&current, context) {
                None => {}
                Some(change @ MoveChange::Progress { .. }) => {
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
        }])
    }

    fn carrying(phase: MovePhase) -> MoveRecord {
        let mut moving = record(phase);
        moving.carries_volumes = true;
        moving.volumes = vec!["/data".into()];
        moving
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
            "target b wrote only 4.0 KiB of default/web-0's volumes in 11 minutes (5.0 GiB so \
             far), under the floor of 64 KiB a second"
        );
    }

    #[test]
    fn an_import_is_judged_only_over_a_whole_window_and_only_below_the_floor() {
        let pace = |gained_bytes, over_ms| ImportPace {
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
            hashing_pace(HASHING_ENTRY_BYTES, 599, IMPORT_WINDOW_MS).course(),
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

    /// #3138: the record's clock is what a new leader (and any cap read
    /// from the record) sees. A trickle must not keep it fresh: progress is
    /// committed only when the import has kept to the floor since the last
    /// commit.
    #[test]
    fn a_trickle_does_not_refresh_the_records_clock() {
        let mut moving = carrying(MovePhase::SourceFenced);
        moving.imported_bytes = 1 << 30;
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
                at_unix_ms: now,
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
        }]);
        assert_eq!(next(&moving, context(&stalled, now)), None);
        let done = BTreeSet::from([
            MoveReport::Importing {
                id: MoveId(1),
                node: NodeId("b".into()),
                bytes: 200,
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
