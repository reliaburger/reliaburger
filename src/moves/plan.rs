//! The leader's pure decision of a move's next step (#657).
//!
//! The leader keeps nothing about a move that a new leader would need: the
//! record is in the council, and the nodes send their reports again on every
//! pass. So a new leader picks a move up where the council has it, and a
//! duplicated or late report can only repeat a change already applied.

use std::collections::BTreeSet;

use super::node::MoveReport;
use super::types::{MoveChange, MovePhase, MoveRecord};
use crate::meat::NodeId;

/// How long a move may wait for its source and target before activation,
/// in milliseconds. After it, the leader cancels the move; the source keeps
/// (or gets back) the replica, which is always safe before activation.
pub const PREPARE_DEADLINE_MS: u64 = 10 * 60 * 1000;

/// How long the target has, after activation, to say it tried to start the
/// replica, in milliseconds. After it the move needs recovery: the replica
/// is the target's, and the leader can't tell whether it runs.
pub const START_DEADLINE_MS: u64 = 10 * 60 * 1000;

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
    /// Now, in milliseconds since the Unix epoch.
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
    let seen = |report: MoveReport| context.reports.contains(&report);
    let waited = context
        .now_unix_ms
        .saturating_sub(record.changed_at_unix_ms);

    if !record.phase.activated() && !record.phase.is_finished() {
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
        if waited > PREPARE_DEADLINE_MS {
            return Some(cancel(format!(
                "{} had not finished after {} minutes",
                record.phase,
                PREPARE_DEADLINE_MS / 60_000
            )));
        }
    }

    // After activation the replica is the target's. If a stop or a scale-in
    // has since taken it away, the target retires it the ordinary way, and
    // there's no start or health left for the move to wait for.
    if record.phase.activated() && context.placed_on != Some(&record.target) {
        return record.phase.next().map(advance);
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
                Some(MoveChange::RecoveryRequired {
                    id: record.id,
                    reason: format!(
                        "{} hasn't said it started {} within {} minutes; the replica is its own \
                         now, so nothing else will start it",
                        record.target,
                        record.replica,
                        START_DEADLINE_MS / 60_000
                    ),
                    at_unix_ms: context.now_unix_ms,
                })
            } else {
                None
            }
        }
        // A cold move leaves nothing on the source that the target needs.
        MovePhase::Active => Some(advance(MovePhase::SourceIndependent)),
        MovePhase::SourceIndependent => seen(MoveReport::Healthy {
            id: record.id,
            node: record.target.clone(),
        })
        .then(|| advance(MovePhase::Completed)),
        MovePhase::Completed | MovePhase::Cancelled | MovePhase::RecoveryRequired => None,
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
}
