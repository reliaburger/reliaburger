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
}

/// The change that takes `record` one step further, if there is one.
/// The progress to commit for a move whose target is importing its volumes:
/// more bytes than the record holds, and the record unchanged for
/// [`PROGRESS_COMMIT_MS`]. Not once the copy is in: the move advances then.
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
    (context
        .now_unix_ms
        .saturating_sub(record.changed_at_unix_ms)
        >= PROGRESS_COMMIT_MS)
        .then_some(MoveChange::Progress {
            id: record.id,
            epoch: record.epoch,
            bytes,
            at_unix_ms: context.now_unix_ms,
        })
}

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
        if let Some(progress) = progress_due(record, &context) {
            return Some(progress);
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
