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

/// How long this leader must itself have watched a move make no progress
/// in its phase before the record's clock may cancel it, in milliseconds.
/// Progress restarts the leader's phase clock (step 2's import reports
/// do, `Watch::progressed`), so a move that keeps progressing never
/// reaches this, however long it takes in all: a big volume import isn't
/// cancelled because leadership changed after thirty minutes. It also
/// gives a new leader time to hear every node's reports before it judges.
/// Leadership that changes faster than this never caps a stuck move,
/// which only an unhealthy council does.
pub const RECORD_CAP_GRACE_MS: u64 = 3 * 60 * 1000;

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
        // A leader that keeps changing restarts `waited` each time; the
        // record's age, with a margin for skew, bounds it.
        let record_age = context
            .now_unix_ms
            .saturating_sub(record.changed_at_unix_ms);
        let capped =
            record_age / RECORD_CLOCK_MARGIN > PREPARE_DEADLINE_MS && waited >= RECORD_CAP_GRACE_MS;
        if waited > PREPARE_DEADLINE_MS || capped {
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
        // A replica with no managed volume has no state to carry.
        MovePhase::SourceFenced => Some(advance(MovePhase::StateReady)),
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
            requested_by: "alice".into(),
            requested_at_unix_ms: 1_000,
            changed_at_unix_ms: 1_000,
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
            MoveChange::Request { .. } => None,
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

    /// #3099 (R2-4): leadership that changes faster than the deadline
    /// restarts every leader's own clock, so the record's age caps it.
    #[test]
    fn a_stuck_move_cancels_by_the_records_clock_when_leaders_keep_changing() {
        let none = BTreeSet::new();
        let mut stuck = record(MovePhase::Prepared);
        stuck.changed_at_unix_ms = 0;
        let flapped = Context {
            waited_ms: RECORD_CAP_GRACE_MS,
            ..context(&none, RECORD_CLOCK_MARGIN * PREPARE_DEADLINE_MS + 3)
        };
        assert_eq!(to(next(&stuck, flapped)), Some(MovePhase::Cancelled));
        // A leader that has only just taken over hasn't heard every node's
        // reports yet: it waits out the grace first.
        let just_elected = Context {
            waited_ms: RECORD_CAP_GRACE_MS - 1,
            ..context(&none, RECORD_CLOCK_MARGIN * PREPARE_DEADLINE_MS + 3)
        };
        assert_eq!(to(next(&stuck, just_elected)), None);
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

    /// #3099 review: a move that keeps progressing (a volume import whose
    /// reported bytes grow restarts the leader's phase clock) is never
    /// capped by the record's clock, though it has sat in one phase for 45
    /// minutes and leadership changed along the way.
    #[test]
    fn a_45_minute_import_that_keeps_progressing_is_never_capped() {
        let none = BTreeSet::new();
        // Step 2 imports in SourceFenced; step 1 advances that phase at
        // once, so a phase that waits stands in for it: the cap doesn't
        // look at the phase.
        let mut importing = record(MovePhase::Prepared);
        importing.changed_at_unix_ms = 0;
        for minute in 0..=45u64 {
            // Progress every pass: this leader's clock is never more than a
            // poll old, whichever leader it is.
            let progressing = Context {
                waited_ms: 2_000,
                ..context(&none, minute * 60_000)
            };
            assert_eq!(to(next(&importing, progressing)), None, "minute {minute}");
        }
        // Once it stops progressing for the grace, the cap ends it.
        let stalled = Context {
            waited_ms: RECORD_CAP_GRACE_MS,
            ..context(&none, 45 * 60_000)
        };
        assert_eq!(to(next(&importing, stalled)), Some(MovePhase::Cancelled));
    }
}
