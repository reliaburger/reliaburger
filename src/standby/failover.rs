//! Failing a standby-protected app over onto its standby (#2114, the
//! second half of 0.4.2's "When a node dies").
//!
//! A failover is one Raft entry, [`FailoverChange`], and everything it
//! changes it changes in that entry, so no reader ever sees half of it:
//!
//! - the replica's ownership epoch goes up by one, and the council places
//!   it on the standby node at that epoch;
//! - a move record in [`MoveMode::Failover`](crate::moves::MoveMode)
//!   records it, already activated (the one-way door of a cold move: the
//!   standby's copy is the replica's from here), with the cut it starts from
//!   and how old that cut was ([`crate::moves::types::FailoverFacts`]);
//! - [`Moves::failed_over_at`](crate::moves::Moves::failed_over_at) names
//!   the new epoch, so the leader refuses the old home's writer lease as
//!   `FailedOver`, which kills its copy at once;
//! - the standby record is rewritten for the new home: a new generation,
//!   the old home as its standby (it's the node most likely to hold a cut
//!   both sides share), and the activated cut as its `base`, so the old
//!   home, when it's back, is brought up to date by an incremental send
//!   against it rather than a full one.
//!
//! [`admit`] decides whether the council takes the entry, from desired state
//! alone, so every replica of the log decides the same way. [`decide`] is
//! the leader's pure decision of which apps to fail over now; the loop that
//! runs it is [`crate::bun::failover`].

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::types::{StandbyPhase, StandbyRecord, WholeCut};
use crate::council::types::DesiredState;
use crate::meat::NodeId;
use crate::meat::types::AppId;
use crate::moves::types::FailoverFacts;
use crate::moves::writer_lease::{FailoverTimings, FailoverView, LEASE, should_fail_over};
use crate::moves::{MovePhase, Replica};

/// The most failovers in flight at once, across the cluster: committed
/// and not yet healthy on their new home, or waiting for their outcome. A
/// partition that cuts off several nodes fails their apps over a few at a
/// time, oldest-declared first, so the survivors aren't swamped by
/// activations and starts (the plan's "failover storms").
pub const MAX_FAILOVERS_AT_ONCE: usize = 2;

/// One failover: a Raft entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverChange {
    /// The app.
    pub app: AppId,
    /// The replica's ordinal.
    pub ordinal: u32,
    /// The home it leaves.
    pub from: NodeId,
    /// The replica's ownership epoch on that home. The new home runs it at
    /// `epoch + 1`.
    pub epoch: u64,
    /// The standby node it starts on.
    pub to: NodeId,
    /// The standby assignment's generation the cut was recorded for.
    pub generation: u64,
    /// The cut's name: it must be the newest the council recorded.
    pub cut: String,
    /// The leader decided it; `false` for `relish volumes failover`.
    pub automatic: bool,
    /// Who asked: `leader`, or the operator's name.
    pub requested_by: String,
    /// How long the leader had seen the home dead, in milliseconds, for an
    /// automatic failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_dead_for_ms: Option<u64>,
    /// When the leader last heard from the home (its last lease renewal, or
    /// the leader's takeover if it never renewed), on the leader's clock:
    /// the writes a failover loses are those between the cut and this, and
    /// what the home wrote under its last lease after it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_heard_unix_ms: Option<u64>,
    /// When, on the leader's clock.
    pub at_unix_ms: u64,
}

impl FailoverChange {
    /// The replica it fails over.
    pub fn replica(&self) -> Replica {
        Replica {
            app: self.app.clone(),
            ordinal: self.ordinal,
        }
    }

    /// The most it may lose, starting from a cut taken at `taken_unix_ms`:
    /// [`loss_bound_ms`], and never more than the cut's age now, since the
    /// home has stopped by the time the council takes a failover.
    fn loss_bound_ms(&self, taken_unix_ms: u64) -> u64 {
        let age_ms = self.at_unix_ms.saturating_sub(taken_unix_ms);
        self.home_heard_unix_ms.map_or(age_ms, |heard| {
            loss_bound_ms(taken_unix_ms, heard).min(age_ms)
        })
    }

    /// Whether it's in `state` already: the replica was handed to `to` at
    /// `epoch + 1` by a failover. What a leader that doesn't know a write's
    /// outcome reads once it has proved it leads.
    pub fn applied_in(&self, state: &DesiredState) -> bool {
        let replica = self.replica();
        state.moves.failed_over_at(&replica) == Some(self.epoch + 1)
            && placed_on(state, &replica).as_ref() == Some(&self.to)
    }
}

/// Why the council refused a failover.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FailoverRefusal {
    /// The app is gone, or has no `[standby]`.
    #[error("app {0} has no [standby]")]
    NoStandby(String),
    /// Desired state doesn't place the replica on the home the change
    /// names, at that epoch.
    #[error("{replica} is on {actual} at epoch {actual_epoch}, not {named} at {epoch}")]
    NotPlaced {
        /// The replica.
        replica: String,
        /// The home the change named.
        named: String,
        /// The epoch the change named.
        epoch: u64,
        /// Where it is, or `nowhere`.
        actual: String,
        /// Its epoch.
        actual_epoch: u64,
    },
    /// No standby holds a cut a failover may start from.
    #[error("{app} has no standby holding a whole cut of its current home and epoch{why}")]
    NoUsableCut {
        /// The app.
        app: String,
        /// What the record says instead, with a leading `: `.
        why: String,
    },
    /// The app was started afresh with a new volume, and its standby keeps
    /// the last copy of the old one (#3453): no one may fail it over onto
    /// that copy until the operator drops `[standby]`.
    #[error(
        "{app} was started afresh on {node} with a new volume, and its standby on {holder} keeps \
         the last copy of the one before, so a failover would throw away what the app wrote \
         since. {}. To give it one, {}",
        super::advice::NO_STANDBY_MEANWHILE,
        super::advice::start_over(holder)
    )]
    StartedAfresh {
        /// The app.
        app: String,
        /// The node it was first started afresh on.
        node: String,
        /// The node holding the old volume's copy.
        holder: String,
    },
    /// The change names another node, generation or cut than the record.
    #[error(
        "{app}'s standby holds cut {held} of generation {generation} on {node}; the failover named {named}"
    )]
    OtherCut {
        /// The app.
        app: String,
        /// What the record holds.
        held: String,
        /// Its generation.
        generation: u64,
        /// Its node.
        node: String,
        /// What the change named, in words.
        named: String,
    },
    /// A move of the replica is in flight, or waits for recovery.
    #[error("{replica} is in move {id}; it must end before a failover")]
    Moving {
        /// The replica.
        replica: String,
        /// The move.
        id: String,
    },
    /// The leader decided it, and it may lose more than the app's window
    /// (#3385). Only an operator may.
    #[error(
        "{app} may lose up to {} of writes, past its max_loss of {}, so only an operator may \
         fail it over (`relish volumes failover`)",
        super::evidence::short_duration(loss_ms.div_ceil(1000)),
        super::evidence::short_duration(max_loss_ms / 1000)
    )]
    OverWindow {
        /// The app.
        app: String,
        /// The most it may lose, in milliseconds.
        loss_ms: u64,
        /// Its `max_loss`, in milliseconds.
        max_loss_ms: u64,
    },
    /// The standby node is retired.
    #[error("{0} is retired, so nothing may start there")]
    Retired(String),
}

/// What a failover the council took changed beyond the records, for the
/// state machine to finish in the same entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailoverApplied {
    /// The same failover again: nothing changed.
    Unchanged,
    /// Place the replica on `target`.
    Activated {
        /// The replica.
        replica: Replica,
        /// Its new home.
        target: NodeId,
    },
}

fn placed_on(state: &DesiredState, replica: &Replica) -> Option<NodeId> {
    state
        .scheduling
        .get(&replica.app)?
        .iter()
        .find(|placement| placement.ordinal == replica.ordinal)
        .map(|placement| placement.node_id.clone())
}

/// Whether every ownership epoch of `replica` from `from` up to `to` came
/// from a cancelled move: the replica went nowhere in between, so a cut
/// taken at `from` is of the volume it runs on at `to` (review of #3292,
/// H1). A move cancelled before activation hands the replica back to its
/// source at the next epoch; any other epoch change (an activation, a
/// failover) moved it. A move record the council has forgotten proves
/// nothing, so it doesn't bridge.
pub fn bridged_by_cancels(
    moves: &crate::moves::Moves,
    replica: &Replica,
    from: u64,
    to: u64,
) -> bool {
    (from..to).all(|epoch| {
        let at: Vec<&crate::moves::MoveRecord> = moves
            .records
            .values()
            .filter(|record| &record.replica == replica && record.epoch == epoch)
            .collect();
        !at.is_empty() && at.iter().all(|record| record.phase == MovePhase::Cancelled)
    })
}

/// The cut a failover of `record`'s app may start from, with its node and
/// the generation it was received for: the newest whole cut recorded of
/// the volume ([`StandbyRecord::last_whole_cut`], kept while a replacement
/// standby seeds), which must copy the replica as it's placed now (`home`
/// at `epoch`), and be on another node. The cut's epoch is `epoch`, or an
/// earlier one the replica only left through cancelled moves
/// ([`bridged_by_cancels`]): a home that dies during a drain whose move it
/// cancelled still has its copy. None once the app was started afresh
/// with a new volume, back on its old home or not: the copy isn't of the
/// volume it runs on (#3453).
pub fn usable_for<'a>(
    state: &DesiredState,
    record: &'a StandbyRecord,
    home: &NodeId,
    epoch: u64,
) -> Option<&'a WholeCut> {
    if record.new_volume_on.is_some() || &record.home != home || record.epoch > epoch {
        return None;
    }
    let whole = record.last_whole_cut.as_ref()?;
    if &whole.node == home || whole.cut.epoch > epoch {
        return None;
    }
    let replica = Replica {
        app: record.app.clone(),
        ordinal: record.ordinal,
    };
    (whole.cut.epoch == epoch || bridged_by_cancels(&state.moves, &replica, whole.cut.epoch, epoch))
        .then_some(whole)
}

fn no_usable_cut(
    app: &AppId,
    record: Option<&StandbyRecord>,
    home: &NodeId,
    epoch: u64,
) -> FailoverRefusal {
    if let Some((first, whole)) = record.and_then(|record| {
        record
            .new_volume_on
            .as_ref()
            .zip(record.last_whole_cut.as_ref())
    }) {
        return FailoverRefusal::StartedAfresh {
            app: app.to_string(),
            node: first.to_string(),
            holder: whole.node.to_string(),
        };
    }
    let why = match record {
        None => ": it has no standby record".to_string(),
        Some(record) if &record.home != home => format!(
            ": its standby copies {}, not {home}, where it runs now",
            record.home
        ),
        Some(record) => match &record.last_whole_cut {
            Some(whole) if whole.cut.epoch != epoch => format!(
                ": the whole copy on {} is of epoch {}, and the replica has moved since (it's \
                 at {epoch})",
                whole.node, whole.cut.epoch
            ),
            Some(whole) if &whole.node == home => {
                format!(": its only whole copy is on {home} itself")
            }
            Some(_) => String::new(),
            None => match record.phase {
                StandbyPhase::Lost => format!(
                    ": it has no standby ({}), and no node holds a whole copy",
                    record.reason.as_deref().unwrap_or("lost")
                ),
                _ => {
                    ": its standby is still seeding, and no node holds a whole copy yet".to_string()
                }
            },
        },
    };
    FailoverRefusal::NoUsableCut {
        app: app.to_string(),
        why,
    }
}

/// Whether the council takes `change`, read from desired state. `Ok(true)`
/// is the same failover already applied, which changes nothing.
pub fn admit(state: &DesiredState, change: &FailoverChange) -> Result<bool, FailoverRefusal> {
    let replica = change.replica();
    if change.applied_in(state)
        && state.moves.latest_for(&replica).is_some_and(|record| {
            record.source == change.from
                && record.epoch == change.epoch
                && record
                    .failover
                    .as_ref()
                    .is_some_and(|facts| facts.cut.name == change.cut)
        })
    {
        return Ok(true);
    }
    let has_standby = state
        .apps
        .get(&change.app)
        .is_some_and(|spec| spec.standby.is_some());
    if !has_standby {
        return Err(FailoverRefusal::NoStandby(change.app.to_string()));
    }
    let actual = placed_on(state, &replica);
    let actual_epoch = state.moves.epoch(&replica);
    if actual.as_ref() != Some(&change.from) || actual_epoch != change.epoch {
        return Err(FailoverRefusal::NotPlaced {
            replica: replica.to_string(),
            named: change.from.to_string(),
            epoch: change.epoch,
            actual: actual.map_or_else(|| "nowhere".to_string(), |node| node.to_string()),
            actual_epoch,
        });
    }
    if let Some(record) = state
        .moves
        .latest_for(&replica)
        .filter(|record| !record.phase.is_finished() || record.phase == MovePhase::RecoveryRequired)
    {
        return Err(FailoverRefusal::Moving {
            replica: replica.to_string(),
            id: record.id.to_string(),
        });
    }
    let record = state.standbys.get(&change.app);
    let Some(whole) =
        record.and_then(|record| usable_for(state, record, &change.from, change.epoch))
    else {
        return Err(no_usable_cut(
            &change.app,
            record,
            &change.from,
            change.epoch,
        ));
    };
    if whole.node != change.to
        || whole.cut.name != change.cut
        || whole.generation != change.generation
    {
        return Err(FailoverRefusal::OtherCut {
            app: change.app.to_string(),
            held: whole.cut.name.clone(),
            generation: whole.generation,
            node: whole.node.to_string(),
            named: format!(
                "cut {} of generation {} on {}",
                change.cut, change.generation, change.to
            ),
        });
    }
    if state
        .security_state
        .crl
        .retired_nodes
        .contains_key(&change.to.0)
    {
        return Err(FailoverRefusal::Retired(change.to.to_string()));
    }
    // The limit is the council's to hold, not only the leader's to judge:
    // the window may have been lowered since it did.
    let loss_ms = change.loss_bound_ms(whole.cut.taken_at_unix_ms);
    let max_loss_ms = state
        .apps
        .get(&change.app)
        .and_then(|spec| spec.standby.as_ref())
        .map_or(0, |standby| standby.max_loss.as_millis());
    if change.automatic && loss_ms > max_loss_ms {
        return Err(FailoverRefusal::OverWindow {
            app: change.app.to_string(),
            loss_ms,
            max_loss_ms,
        });
    }
    Ok(false)
}

/// Apply `change` to the move and standby records of `state`, once
/// [`admit`] took it. The caller places the replica on the target in the
/// same entry.
pub fn apply(
    state: &mut DesiredState,
    change: &FailoverChange,
) -> Result<FailoverApplied, FailoverRefusal> {
    if admit(state, change)? {
        return Ok(FailoverApplied::Unchanged);
    }
    let replica = change.replica();
    let spec = state
        .apps
        .get(&change.app)
        .cloned()
        .ok_or_else(|| FailoverRefusal::NoStandby(change.app.to_string()))?;
    let max_loss_ms = spec
        .standby
        .as_ref()
        .map_or(0, |standby| standby.max_loss.as_millis());
    let cut = state
        .standbys
        .get(&change.app)
        .and_then(|record| record.last_whole_cut.as_ref())
        .map(|whole| whole.cut.clone())
        .ok_or_else(|| no_usable_cut(&change.app, None, &change.from, change.epoch))?;
    let managed: Vec<&crate::config::VolumeSpec> = spec
        .volumes
        .iter()
        .filter(|volume| volume.source.is_none())
        .collect();
    let volumes = managed
        .iter()
        .map(|volume| volume.path.display().to_string())
        .collect();
    let sized = managed.iter().any(|volume| volume.size.is_some());
    let facts = FailoverFacts {
        cut: cut.clone(),
        generation: change.generation,
        automatic: change.automatic,
        max_loss_ms,
        cut_age_ms: change.at_unix_ms.saturating_sub(cut.taken_at_unix_ms),
        loss_bound_ms: change.loss_bound_ms(cut.taken_at_unix_ms),
        home_dead_for_ms: change.home_dead_for_ms,
    };
    state.moves.record_failover(
        &replica,
        &change.from,
        &change.to,
        change.epoch,
        crate::meat::deploy_types::rollout_fingerprint(&spec),
        volumes,
        sized,
        &change.requested_by,
        facts,
        change.at_unix_ms,
    );
    state.standbys.hand_over(
        &change.app,
        &change.to,
        &change.from,
        change.epoch + 1,
        cut,
        change.at_unix_ms,
    );
    Ok(FailoverApplied::Activated {
        replica,
        target: change.to.clone(),
    })
}

/// The most an app may lose when it fails over onto a cut taken at
/// `taken_unix_ms` and its home was last heard from at `heard_unix_ms`, in
/// milliseconds: what the home wrote from the cut to its last word, and
/// what it may have written after it, cut off but still under its last
/// writer lease.
///
/// The whole [`LEASE`] counts, although the home's owner kills the app
/// [`KILL_BUDGET`](crate::moves::writer_lease::KILL_BUDGET) sooner. Those
/// seconds pay for what the sum can't see: a clock running slow over the
/// lease, a kill that takes a moment, and the home's and the leaders' wall
/// clocks disagreeing by a few seconds.
pub fn loss_bound_ms(taken_unix_ms: u64, heard_unix_ms: u64) -> u64 {
    let lease_ms = u64::try_from(LEASE.as_millis()).unwrap_or(u64::MAX);
    heard_unix_ms
        .saturating_add(lease_ms)
        .saturating_sub(taken_unix_ms)
}

/// [`loss_bound_ms`] in whole seconds, rounded up, as every line that shows
/// it says it.
pub fn loss_bound_secs(taken_unix_ms: u64, heard_unix_ms: u64) -> u64 {
    loss_bound_ms(taken_unix_ms, heard_unix_ms).div_ceil(1000)
}

/// Whether the leader may fail an app over by itself onto that cut: only
/// when all it may lose ([`loss_bound_ms`]) is inside its `max_loss`. An
/// operator may fail over past it.
pub fn within_window(taken_unix_ms: u64, heard_unix_ms: u64, max_loss_ms: u64) -> bool {
    loss_bound_ms(taken_unix_ms, heard_unix_ms) <= max_loss_ms
}

/// Why the leader leaves an app's failover to an operator, when it does
/// (review of #3292): each is a case where failing over by itself would
/// lose more than the app's window promised, throw a volume away, or fail
/// over a node someone took down on purpose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Withheld {
    /// The app says `failover = "manual"`.
    Manual,
    /// The standby is held back: the copy kept is of a volume the app no
    /// longer runs on (#3298).
    HeldBack,
    /// No standby of the current assignment holds a whole copy: the one
    /// there is an older standby's, kept while a new one seeds.
    NotSettled,
    /// The copy was so old when the home was last heard from that what the
    /// home wrote since the cut, with what it may write under its last
    /// lease, is past the window ([`within_window`]).
    CopyTooOld {
        /// Its age then, in milliseconds.
        age_ms: u64,
        /// The app's `max_loss`, in milliseconds.
        max_loss_ms: u64,
    },
    /// The home is cordoned (cordoned by hand, draining, or held by an OS
    /// rollout or an upgrade): planned downtime waits rather than lose up
    /// to the window.
    HomeCordoned(String),
    /// The standby's node says it can't stop the app if its workload owner
    /// dies (#3284).
    TargetCannotFence(String),
    /// The standby's node hasn't reported yet whether it can (#3363): a
    /// leader hears each node's capabilities afresh after it takes over,
    /// within a few report intervals. Nothing for an operator to do yet.
    TargetNotReported(String),
    /// The standby's node is alive in gossip but its reports to the leader
    /// are overdue, by `overdue_secs`: past the grace a new leader or a
    /// rejoining node gets, so something is wrong with its Bun or the path
    /// to the leader (review of #3363).
    TargetReportOverdue {
        /// The node.
        node: String,
        /// How long past its report deadline, in seconds.
        overdue_secs: u64,
    },
}

impl Withheld {
    /// Whether the leader waits only for a node's next report, which comes
    /// by itself within seconds, so there's nothing to ask of an operator
    /// (#3363).
    pub fn waits_for_report(&self) -> bool {
        matches!(self, Withheld::TargetNotReported(_))
    }

    /// Whether `relish volumes failover` would accept the failover despite
    /// this reason. The fencing reasons hold the manual path back too: it
    /// never starts the app on a node that may not be able to stop it.
    pub fn by_hand_possible(&self) -> bool {
        !matches!(
            self,
            Withheld::TargetCannotFence(_)
                | Withheld::TargetNotReported(_)
                | Withheld::TargetReportOverdue { .. }
        )
    }
}

/// What the leader knows of whether a standby's node can stop an app whose
/// workload owner dies (the `writer_lease` capability), from the reports
/// it has heard this term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetFencing {
    /// It reported that it can.
    Fences,
    /// It reported that it can't.
    CannotFence,
    /// No report yet, within the grace a new leader or a joining node gets
    /// ([`crate::reporting::aggregator::AggregatedState::capability_overdue_since`]).
    NotReportedYet,
    /// No report, past that grace by `overdue_secs`.
    Overdue {
        /// How long past the deadline, in seconds.
        overdue_secs: u64,
    },
}

impl TargetFencing {
    /// What a node's capability report says, or [`Self::NotReportedYet`]
    /// without one.
    pub fn from_report(writer_lease: Option<bool>) -> Self {
        match writer_lease {
            Some(true) => Self::Fences,
            Some(false) => Self::CannotFence,
            None => Self::NotReportedYet,
        }
    }

    /// Why the leader won't start an app on `node` with this answer, or
    /// `None` when it fences.
    pub fn reason(self, node: &NodeId) -> Option<Withheld> {
        let node = node.0.clone();
        match self {
            Self::Fences => None,
            Self::CannotFence => Some(Withheld::TargetCannotFence(node)),
            Self::NotReportedYet => Some(Withheld::TargetNotReported(node)),
            Self::Overdue { overdue_secs } => {
                Some(Withheld::TargetReportOverdue { node, overdue_secs })
            }
        }
    }

    /// `node`'s entry in `known`, a map from [`fencing_map`]: a node not in
    /// it hasn't reported yet.
    pub fn of(known: &FencingMap, node: &NodeId) -> Self {
        known.get(node).copied().unwrap_or(Self::NotReportedYet)
    }
}

/// What [`fencing_map`] returns.
pub type FencingMap = std::collections::HashMap<NodeId, TargetFencing>;

/// Every node the leader's reports say something about, at `now`: what its
/// capability report says, or, for a node with none whose capability
/// report is past its deadline (it never sent one this term, or stopped),
/// how long past.
/// A node in neither isn't in the map: no report yet, within its grace.
pub fn fencing_map(
    reports: &crate::reporting::aggregator::AggregatedState,
    now: tokio::time::Instant,
) -> FencingMap {
    let mut known: FencingMap = reports
        .capability_overdue_since
        .iter()
        .map(|(node, since)| {
            let overdue_secs = now.saturating_duration_since(*since).as_secs();
            (node.clone(), TargetFencing::Overdue { overdue_secs })
        })
        .collect();
    for (node, report) in &reports.capabilities {
        known.insert(
            node.clone(),
            TargetFencing::from_report(Some(report.capabilities.writer_lease)),
        );
    }
    known
}

impl std::fmt::Display for Withheld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secs = |ms: u64| super::evidence::short_duration(ms / 1000);
        match self {
            Withheld::Manual => f.write_str("the app says failover = \"manual\""),
            Withheld::HeldBack => f.write_str(
                "its standby keeps the copy of a volume the app no longer runs on, so failing \
                 over would throw the new volume away",
            ),
            Withheld::NotSettled => f.write_str(
                "its standby is still seeding, and the only whole copy is an earlier \
                 standby's",
            ),
            Withheld::CopyTooOld {
                age_ms,
                max_loss_ms,
            } => write!(
                f,
                "its copy was {} old when its node was last heard from (or this leader took \
                 over), and the node may have gone on writing for {} more under its writer \
                 lease: up to {} of writes, past its max_loss of {}",
                secs(*age_ms),
                secs(loss_bound_ms(0, 0)),
                super::evidence::short_duration(loss_bound_secs(0, *age_ms)),
                secs(*max_loss_ms)
            ),
            Withheld::HomeCordoned(node) => write!(
                f,
                "{node} is cordoned (by hand, a drain, an OS rollout or an upgrade), so its \
                 downtime is taken as planned"
            ),
            Withheld::TargetCannotFence(node) => write!(
                f,
                "{node} can't stop the app if its workload owner dies (rootless runc and host \
                 processes outside a cgroup can't), as the writer lease needs"
            ),
            Withheld::TargetNotReported(node) => write!(
                f,
                "{node} hasn't reported yet whether it can stop the app if its workload owner \
                 dies, as the writer lease needs; a new leader hears it within seconds"
            ),
            Withheld::TargetReportOverdue { node, overdue_secs } => write!(
                f,
                "{node} hasn't sent the leader its capability report ({} past its deadline), so it isn't \
                 known whether it can stop the app if its workload owner dies, as the writer \
                 lease needs; check its Bun (`relish wtf`, and its log)",
                secs(overdue_secs.saturating_mul(1000))
            ),
        }
    }
}

/// Why the leader would leave `change`, a candidate from [`candidates`],
/// to an operator, or `None` when it may fail it over by itself.
/// `home_heard_unix_ms` is when the home was last heard from, on the
/// leader's clock; `target` what the leader knows of the standby's node's
/// writer lease.
pub fn withheld(
    state: &DesiredState,
    change: &FailoverChange,
    home_heard_unix_ms: u64,
    target: TargetFencing,
) -> Option<Withheld> {
    withheld_all(state, change, home_heard_unix_ms, target)
        .into_iter()
        .next()
}

/// Every reason [`withheld`] would give, in the order it checks them, not
/// only the first: what the resilience assessment names when it says a
/// standby wouldn't take over (#3305). Empty when the leader may fail
/// `change` over by itself.
pub fn withheld_all(
    state: &DesiredState,
    change: &FailoverChange,
    home_heard_unix_ms: u64,
    target: TargetFencing,
) -> Vec<Withheld> {
    let mut reasons = Vec::new();
    let Some(standby) = state
        .apps
        .get(&change.app)
        .and_then(|spec| spec.standby.as_ref())
    else {
        return reasons;
    };
    if standby.failover == super::spec::FailoverMode::Manual {
        reasons.push(Withheld::Manual);
    }
    let Some(record) = state.standbys.get(&change.app) else {
        return reasons;
    };
    if record.held_back() {
        reasons.push(Withheld::HeldBack);
    }
    // Settled, or re-seeding only because a cancelled move handed the
    // replica back at a new epoch, onto the node that holds the copy.
    let Some(whole) = record.last_whole_cut.as_ref() else {
        return reasons;
    };
    let replica = change.replica();
    let rebridged = record.node.as_ref() == Some(&whole.node)
        && bridged_by_cancels(&state.moves, &replica, whole.cut.epoch, change.epoch);
    if !record.settled() && !rebridged {
        reasons.push(Withheld::NotSettled);
    }
    let age_ms = home_heard_unix_ms.saturating_sub(whole.cut.taken_at_unix_ms);
    let max_loss_ms = standby.max_loss.as_millis();
    if !within_window(whole.cut.taken_at_unix_ms, home_heard_unix_ms, max_loss_ms) {
        reasons.push(Withheld::CopyTooOld {
            age_ms,
            max_loss_ms,
        });
    }
    // Smoker's node-drain fault isn't planned downtime: a game day that
    // kills the home is what failover is for.
    use crate::cluster::cordon::CordonReason;
    let planned = [
        CordonReason::Operator,
        CordonReason::Drain,
        CordonReason::Upgrade,
        CordonReason::OsRollout,
    ];
    if planned
        .into_iter()
        .any(|reason| state.cordons.holds(&change.from.0, reason))
    {
        reasons.push(Withheld::HomeCordoned(change.from.0.clone()));
    }
    // No report yet isn't a "no" (#3363): a leader that has just taken
    // over hears each node's capabilities afresh, within seconds.
    reasons.extend(target.reason(&change.to));
    reasons
}

/// What the leader knows about one standby-protected app when it considers
/// failing it over, on its own clock.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The failover it would write, with everything but the time filled in.
    pub change: FailoverChange,
    /// How long this leader has seen the home dead in gossip, if it does.
    pub home_dead_for: Option<Duration>,
    /// How long since this leader last granted the home's writer lease, or
    /// since it took over ([`crate::moves::writer_lease::WriterContacts::silence`]).
    pub home_silence: Duration,
    /// The standby node is alive in gossip.
    pub standby_alive: bool,
}

/// The failovers to start now, oldest-declared first: each candidate the
/// writer lease's rule allows ([`should_fail_over`]), at most
/// [`MAX_FAILOVERS_AT_ONCE`] counting the `in_flight` ones. `quorum` is
/// whether the leader has just proved it leads; the loop calls this only
/// after a proof, so it passes `true`, and the rule's own test of it is
/// kept for the model, which can pass `false`.
pub fn decide(
    candidates: Vec<Candidate>,
    in_flight: usize,
    quorum: bool,
    timings: &FailoverTimings,
) -> Vec<Candidate> {
    let mut ready: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| {
            should_fail_over(
                &FailoverView {
                    home_dead_for: candidate.home_dead_for,
                    home_silence: candidate.home_silence,
                    quorum,
                    standby_ready: candidate.standby_alive,
                },
                timings,
            )
        })
        .collect();
    // Longest dead first; the app's name breaks ties, so every leader picks
    // the same.
    ready.sort_by(|a, b| {
        b.home_dead_for
            .cmp(&a.home_dead_for)
            .then_with(|| a.change.app.cmp(&b.change.app))
    });
    ready.truncate(MAX_FAILOVERS_AT_ONCE.saturating_sub(in_flight));
    ready
}

/// The failovers in flight in `state`: committed and not yet ended.
pub fn in_flight(state: &DesiredState) -> usize {
    state
        .moves
        .live()
        .filter(|record| record.mode == crate::moves::MoveMode::Failover)
        .count()
}

/// The candidates `state` holds: every standby-protected app whose standby
/// holds a usable cut of its current placement, with the leader's facts
/// left for the caller (`home_dead_for`, `home_silence`, `standby_alive`
/// start empty). `automatic_only` leaves out apps that say
/// `failover = "manual"`.
pub fn candidates(state: &DesiredState, automatic_only: bool) -> Vec<FailoverChange> {
    let mut found = BTreeMap::new();
    for (app, spec) in state.apps.iter() {
        let Some(standby) = &spec.standby else {
            continue;
        };
        if automatic_only && standby.failover == super::spec::FailoverMode::Manual {
            continue;
        }
        let Some(record) = state.standbys.get(app) else {
            continue;
        };
        let replica = Replica {
            app: app.clone(),
            ordinal: record.ordinal,
        };
        let Some(home) = placed_on(state, &replica) else {
            continue;
        };
        let epoch = state.moves.epoch(&replica);
        // A record held back keeps the last copy of a volume the app no
        // longer runs on: failing over onto it would throw away the new
        // one. That's an operator's call (`relish volumes failover`), never
        // the leader's ([`withheld`] says so too).
        if automatic_only && record.held_back() {
            continue;
        }
        let Some(whole) = usable_for(state, record, &home, epoch) else {
            continue;
        };
        if state.moves.holds(&replica) {
            continue;
        }
        found.insert(
            app.clone(),
            FailoverChange {
                app: app.clone(),
                ordinal: record.ordinal,
                from: home,
                epoch,
                to: whole.node.clone(),
                generation: whole.generation,
                cut: whole.cut.name.clone(),
                automatic: true,
                requested_by: "leader".to_string(),
                home_dead_for_ms: None,
                home_heard_unix_ms: None,
                at_unix_ms: 0,
            },
        );
    }
    found.into_values().collect()
}

/// What `relish volumes failover` sends to `POST /v1/volumes/failover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailoverCommand {
    /// The app.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// The node to start it on: its standby, which must hold a whole cut.
    /// Left out, the standby.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The operator's word that the home is off, and not paused: a failover
    /// by hand skips gossip's two minutes, never the writer lease's wait
    /// (#2114).
    #[serde(default)]
    pub yes: bool,
}

/// The failover an operator asks for with `relish volumes failover`: `app`
/// onto `to` (its standby when `None`), checked as the council will check
/// it. Who and when are the caller's to fill in.
pub fn manual(
    state: &DesiredState,
    app: &AppId,
    to: Option<&NodeId>,
) -> Result<FailoverChange, FailoverRefusal> {
    if !state
        .apps
        .get(app)
        .is_some_and(|spec| spec.standby.is_some())
    {
        return Err(FailoverRefusal::NoStandby(app.to_string()));
    }
    let record = state.standbys.get(app);
    let ordinal = record.map_or(0, |record| record.ordinal);
    let replica = Replica {
        app: app.clone(),
        ordinal,
    };
    let epoch = state.moves.epoch(&replica);
    let Some(from) = placed_on(state, &replica) else {
        return Err(FailoverRefusal::NotPlaced {
            replica: replica.to_string(),
            named: "its home".to_string(),
            epoch,
            actual: "nowhere".to_string(),
            actual_epoch: epoch,
        });
    };
    let usable = record.and_then(|record| usable_for(state, record, &from, epoch));
    let whole = usable.ok_or_else(|| no_usable_cut(app, record, &from, epoch))?;
    let change = FailoverChange {
        app: app.clone(),
        ordinal,
        from,
        epoch,
        to: to.cloned().unwrap_or_else(|| whole.node.clone()),
        generation: whole.generation,
        cut: whole.cut.name.clone(),
        automatic: false,
        requested_by: String::new(),
        home_dead_for_ms: None,
        home_heard_unix_ms: None,
        at_unix_ms: 0,
    };
    admit(state, &change)?;
    Ok(change)
}

#[cfg(test)]
mod tests;
