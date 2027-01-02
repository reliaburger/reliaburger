//! What the leader does next about a check.
//!
//! [`next_step`] looks at the council's record, what the nodes say and the
//! clock, and names one thing to do. It keeps nothing between calls: a leader
//! that has just been elected gets the same answer as the one that's gone, and
//! every step can be taken twice without harm.
//!
//! Three rules hold everywhere:
//!
//! - **Not heard isn't no.** A new leader knows nothing for its first
//!   seconds. Silence makes it wait, and never makes a check `failed`.
//! - **The fault goes before the verdict.** A check whose fault may still run
//!   isn't finished, unless the cluster had no leader, or a node won't let go
//!   of it, for an hour.
//! - **Every check ends.** Each wait has a last moment.
//!
//! **No clock decides anything.** Nodes give ages ("it started 40 s ago"), never
//! times, because their clocks may differ from the leader's. Two leaders'
//! clocks may differ as well, so how old a phase is comes from the
//! [`super::stopwatch`]. The leader's clock is only written down, for people.

use std::collections::BTreeMap;

use super::bounded::{Capped, ShortText};
use super::judge::{
    Disturbance, Doubt, Evidence, Failure, Judgement, OldVersion, Stage, Verdict, Window,
    compare_old_version, judge,
};
use super::record::{
    CheckId, CheckRecord, CheckResult, Checks, Findings, Measured, MeasuredRequests, Phase,
    StoredFaultAction, TimeSpan, Undo, UndoBlock, UndoOrder, Windows,
};
use super::stopwatch::Ages;
use crate::meat::{AppId, NodeId};
use crate::proposal::AppChange;

/// How long after a window's end it can still be judged. Later than that the
/// counts may be gone.
pub const JUDGED_WITHIN_MS: u64 = 60 * 60 * 1000;

/// How long the leader keeps asking nodes that don't answer. It counts from
/// when the answer was due, or from when this leader took over.
pub const ANSWERED_WITHIN_MS: u64 = 60 * 1000;

/// How long after its planned end a fault ends by itself.
///
/// The shared window begins when the last node has the fault, and the leader
/// may need [`ANSWERED_WITHIN_MS`] to get it there. So the first node's has to
/// last that much longer, with room for the order to clear it.
pub const FAULT_EXPIRES_AFTER_MS: u64 = ANSWERED_WITHIN_MS + 30 * 1000;

/// How far one changed app's rollout is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rollout {
    /// Every replica runs the new spec, ready.
    Ready,
    /// Not yet.
    Running,
    /// It gave up.
    Failed,
    /// This leader hasn't heard from every node that would know.
    NotHeard,
}

/// What one node says about the check's fault, which it knows by the check's
/// id. It remembers a fault that's over, and never starts one twice.
///
/// A fault is over when it's cleared, when it expires, or when Bun restarts.
/// An instance that gets replaced because of it doesn't end it: that's the
/// cluster healing, which is what the check wants to see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeFault {
    /// Never had it.
    NotThere,
    /// Has it now.
    Active {
        /// How long ago it started.
        started_ago_ms: u64,
    },
    /// Had it. A kill is over as soon as it's done.
    Over {
        /// How long ago it started.
        started_ago_ms: u64,
        /// How long ago it ended.
        ended_ago_ms: u64,
    },
    /// Had it, and can't tell when: its clock began again when the machine
    /// rebooted, which also ended the fault.
    OverSinceReboot,
    /// Was asked, and didn't answer.
    NotHeard,
}

/// What the leader knows when it asks for the next step.
#[derive(Debug, Clone)]
pub struct Seen {
    /// The leader's clock, for the record. Nothing is decided by it.
    pub now_unix_ms: u64,
    /// How long this leader has led.
    pub leading_for_ms: u64,
    /// How old the change and the phase are, by this leader's stopwatch.
    pub ages: Ages,
    /// The changed apps' rollouts. One that's missing hasn't been heard of.
    pub rollouts: BTreeMap<AppId, Rollout>,
    /// What else happened to the changed apps since the change was written;
    /// `None` when this leader can't tell yet. Looked at only during
    /// [`Phase::RollingOut`]: afterwards the judge does it, per window.
    pub rollout_disturbed: Option<Vec<Disturbance>>,
    /// Whether every replica of the measured app is ready; `None` when this
    /// leader hasn't heard from every node that would know.
    pub ready: Option<bool>,
    /// Every node the fault belongs on. Looked at only from
    /// [`Phase::FaultStarting`] on.
    pub fault: BTreeMap<NodeId, NodeFault>,
    /// Why this leader's order for the fault was refused, if it was.
    pub fault_refused: Option<ShortText>,
}

/// How long the apps get. From their specs, so every leader has the same.
#[derive(Debug, Clone, Copy)]
pub struct Allowed {
    /// For the rollout, from the change on.
    pub rollout_ms: u64,
    /// For the measured app to be ready again once the fault is gone.
    pub ready_again_ms: u64,
}

/// One thing for the leader to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Nothing, yet.
    Wait,
    /// Record that the check has moved on.
    Advance {
        /// Where it goes.
        to: Phase,
        /// Every window so far, this one included.
        windows: Windows,
    },
    /// Tell the nodes that don't have the fault to start it. They all refuse
    /// a second one.
    OrderFault,
    /// Tell the nodes that have the fault to stop it.
    ClearFault,
    /// Read the windows, and then call [`after_reading`].
    Read(Ending),
}

/// Why the windows are read.
#[derive(Debug, Clone, PartialEq)]
pub enum Ending {
    /// A window is over, so the judge has its say.
    Judge,
    /// It's settled already. The numbers still go with the answer, and decide
    /// whether the old version was any better.
    Settled(Verdict, Stage),
}

impl Ending {
    fn doubt(doubt: Doubt, stage: Stage) -> Step {
        Step::Read(Ending::Settled(Verdict::Inconclusive(doubt), stage))
    }
}

/// What to do about `check` now.
pub fn next_step(check: &CheckRecord, allowed: Allowed, seen: &Seen) -> Step {
    match check.phase {
        Phase::RollingOut => rolling_out(check, allowed, seen),
        Phase::Calm => calm(check, seen),
        Phase::FaultStarting => fault_starting(check, seen),
        Phase::Fault => fault(check, seen),
        Phase::FaultClearing => fault_clearing(check, allowed, seen),
        Phase::Finished => Step::Wait,
    }
}

impl Seen {
    /// Whether something due since `overdue_ms` has had its time. A leader
    /// that has only just arrived hasn't given it any.
    fn waited_long_enough(&self, overdue_ms: u64) -> bool {
        overdue_ms.min(self.leading_for_ms) >= ANSWERED_WITHIN_MS
    }

    fn fault_active(&self) -> bool {
        self.fault
            .values()
            .any(|node| matches!(node, NodeFault::Active { .. }))
    }

    fn fault_not_heard_from(&self) -> Vec<NodeId> {
        self.fault
            .iter()
            .filter(|(_, fault)| matches!(fault, NodeFault::NotHeard))
            .map(|(node, _)| node.clone())
            .collect()
    }
}

/// A rollout that fails by itself is the change's fault. One that fails after
/// something else happened proves nothing: a node that died may be why it
/// never got there. That also covers a change that brings nodes down. Nobody
/// can tell the two apart from here, and the answer says what happened.
fn rolling_out(check: &CheckRecord, allowed: Allowed, seen: &Seen) -> Step {
    let of = |app: &AppId| seen.rollouts.get(app).copied().unwrap_or(Rollout::NotHeard);
    let apps_that = |rollout: Rollout| {
        check
            .changes
            .iter()
            .map(|change| &change.app)
            .filter(move |app| of(app) == rollout)
    };
    // The check's own version can't get there any more.
    let replaced = seen.rollout_disturbed.as_ref().is_some_and(|disturbed| {
        disturbed.iter().any(|what| {
            matches!(
                what,
                Disturbance::SpecChanged { .. }
                    | Disturbance::Stopped { .. }
                    | Disturbance::Deleted { .. }
            )
        })
    });
    let overdue = seen.ages.change_ms().checked_sub(allowed.rollout_ms);
    let too_late = overdue.is_some_and(|ms| ms > JUDGED_WITHIN_MS);
    let blame = |failures: Vec<Failure>| match &seen.rollout_disturbed {
        Some(disturbed) if disturbed.is_empty() => {
            Step::Read(Ending::Settled(Verdict::Failed(failures), Stage::Rollout))
        }
        Some(disturbed) => Ending::doubt(Doubt::Disturbed(Capped::of(disturbed)), Stage::Rollout),
        None if too_late => Ending::doubt(Doubt::JudgedTooLate, Stage::Rollout),
        None => Step::Wait,
    };
    if replaced {
        return blame(Vec::new());
    }
    let failed: Vec<Failure> = apps_that(Rollout::Failed)
        .map(|app| Failure::RolloutFailed { app: app.clone() })
        .collect();
    if !failed.is_empty() {
        return blame(failed);
    }
    // Ready counts whenever it's seen: a new leader can't know how long it
    // has been so, and the window hasn't begun.
    if check
        .changes
        .iter()
        .all(|change| of(&change.app) == Rollout::Ready)
    {
        return Step::Advance {
            to: Phase::Calm,
            windows: Windows {
                calm: Some(span(seen.now_unix_ms, check.window_ms)),
                ..check.windows
            },
        };
    }
    if overdue.is_none() {
        return Step::Wait;
    }
    let timed_out: Vec<Failure> = apps_that(Rollout::Running)
        .map(|app| Failure::RolloutTimedOut { app: app.clone() })
        .collect();
    if !timed_out.is_empty() {
        return blame(timed_out);
    }
    if too_late {
        return Ending::doubt(Doubt::JudgedTooLate, Stage::Rollout);
    }
    Step::Wait
}

fn calm(check: &CheckRecord, seen: &Seen) -> Step {
    match seen.ages.phase_ms.checked_sub(check.window_ms) {
        None => Step::Wait,
        Some(overdue) if overdue > JUDGED_WITHIN_MS => {
            Ending::doubt(Doubt::JudgedTooLate, Stage::Calm)
        }
        Some(_) => Step::Read(Ending::Judge),
    }
}

fn fault_starting(check: &CheckRecord, seen: &Seen) -> Step {
    let Some(fault) = &check.fault else {
        // The council never writes this phase without one.
        return Ending::doubt(Doubt::JudgedTooLate, Stage::Calm);
    };
    let waited = seen.ages.phase_ms;
    let not_heard = seen.fault_not_heard_from();
    let gave_up = seen.waited_long_enough(waited);

    let doubt = if let Some(reason) = &seen.fault_refused {
        Doubt::FaultRefused {
            reason: reason.clone(),
        }
    } else if waited > JUDGED_WITHIN_MS {
        Doubt::JudgedTooLate
    } else if !not_heard.is_empty() {
        if !gave_up {
            return Step::Wait;
        }
        Doubt::EventsMissing(Capped::of(&not_heard))
    } else {
        match ran(&seen.fault, &fault.action, fault.window_ms) {
            Ran::Started { started_ago_ms } => {
                let from = seen.now_unix_ms.saturating_sub(started_ago_ms);
                return Step::Advance {
                    to: Phase::Fault,
                    windows: Windows {
                        fault: Some(span(from, fault.window_ms)),
                        ..check.windows
                    },
                };
            }
            Ran::Short => Doubt::FaultEndedEarly,
            Ran::NotEverywhere if !gave_up => return Step::OrderFault,
            Ran::NotEverywhere => Doubt::FaultRefused {
                reason: ShortText::new("the nodes it belongs on didn't start it in time"),
            },
        }
    };

    // It ends here, and a fault that did start goes first. This is when the
    // last one ordered before this leader came would have run out. A leader
    // that restarted may take an old phase for a young one and still order it,
    // so the phase's own age doesn't settle that.
    let expired = waited.min(seen.leading_for_ms)
        >= ANSWERED_WITHIN_MS + fault.window_ms + FAULT_EXPIRES_AFTER_MS;
    // A check ends even if a node never lets go.
    if expired && waited > 2 * JUDGED_WITHIN_MS {
        return Ending::doubt(doubt, Stage::Fault);
    }
    if seen.fault_active() {
        return Step::ClearFault;
    }
    // A node that doesn't answer may have it.
    if !not_heard.is_empty() && !expired {
        return Step::Wait;
    }
    Ending::doubt(doubt, Stage::Fault)
}

fn fault(check: &CheckRecord, seen: &Seen) -> Step {
    match &check.fault {
        // The phase begins after the last node has the fault, and the fault
        // outlives its window by more than that takes.
        Some(fault) if seen.ages.phase_ms < fault.window_ms => Step::Wait,
        // However late it is, the fault goes first.
        _ => Step::Advance {
            to: Phase::FaultClearing,
            windows: check.windows,
        },
    }
}

fn fault_clearing(check: &CheckRecord, allowed: Allowed, seen: &Seen) -> Step {
    let Some(fault) = &check.fault else {
        return Ending::doubt(Doubt::JudgedTooLate, Stage::Calm);
    };
    let waited = seen.ages.phase_ms;
    if waited > JUDGED_WITHIN_MS {
        // A node that still has it has been told so for an hour. The check
        // doesn't wait for it.
        return Ending::doubt(Doubt::JudgedTooLate, Stage::Fault);
    }
    if seen.fault_active() {
        return Step::ClearFault;
    }
    let not_heard = seen.fault_not_heard_from();
    if !not_heard.is_empty() {
        // Once it must have run out by itself, the silence is only about
        // whether it ran.
        let expired = waited.saturating_sub(FAULT_EXPIRES_AFTER_MS);
        if !seen.waited_long_enough(expired) {
            return Step::Wait;
        }
        return Ending::doubt(Doubt::EventsMissing(Capped::of(&not_heard)), Stage::Fault);
    }
    if !matches!(
        ran(&seen.fault, &fault.action, fault.window_ms),
        Ran::Started { .. }
    ) {
        return Ending::doubt(Doubt::FaultEndedEarly, Stage::Fault);
    }
    match seen.ready {
        Some(true) => Step::Read(Ending::Judge),
        Some(false) if waited >= FAULT_EXPIRES_AFTER_MS + allowed.ready_again_ms => {
            Step::Read(Ending::Judge)
        }
        _ => Step::Wait,
    }
}

/// Part of the past, as ages: the nodes answer by their own clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ago {
    /// How long ago it began.
    pub from_ms: u64,
    /// How long ago it ended.
    pub until_ms: u64,
}

impl Ago {
    fn beginning(from_ms: u64, length_ms: u64) -> Self {
        Self {
            from_ms,
            until_ms: from_ms.saturating_sub(length_ms),
        }
    }

    fn ending(until_ms: u64, length_ms: u64) -> Self {
        Self {
            from_ms: until_ms + length_ms,
            until_ms,
        }
    }
}

/// Where the windows lie, for the questions [`Step::Read`] leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsAgo {
    /// Before the change. `None` for a new app, and for a leader that wasn't
    /// there when the change was written: it can't tell where the change is.
    pub before: Option<Ago>,
    /// Without the fault. `None` while the apps roll out, and when nobody can
    /// tell which node had the fault first.
    pub calm: Option<Ago>,
    /// With the fault. `None` unless it ran for its whole window.
    pub fault: Option<Ago>,
}

/// Where the windows of `check` lie now.
///
/// A leader may know less than its predecessor about when a phase began. Its
/// window is then a later one, and never one that reaches into another phase.
pub fn windows_ago(check: &CheckRecord, seen: &Seen) -> WindowsAgo {
    let calm = match check.phase {
        Phase::RollingOut => None,
        Phase::Calm => Some(Ago::beginning(seen.ages.phase_ms, check.window_ms)),
        _ => calm_until_ago(seen).map(|ago| Ago::ending(ago, check.window_ms)),
    };
    let fault = check.fault.as_ref().and_then(|fault| {
        match ran(&seen.fault, &fault.action, fault.window_ms) {
            Ran::Started { started_ago_ms } if started_ago_ms >= fault.window_ms => {
                Some(Ago::beginning(started_ago_ms, fault.window_ms))
            }
            _ => None,
        }
    });
    WindowsAgo {
        before: check
            .windows
            .before
            .and(seen.ages.change_exactly_ms())
            .map(|ago| Ago::ending(ago, check.window_ms)),
        calm,
        fault,
    }
}

/// How long ago the first node had the fault, which is when the calm ended.
/// `None` when a node that can't say may have been the first.
fn calm_until_ago(seen: &Seen) -> Option<u64> {
    let mut first_start = None::<u64>;
    for node in seen.fault.values() {
        match *node {
            NodeFault::NotThere => {}
            NodeFault::Active { started_ago_ms } | NodeFault::Over { started_ago_ms, .. } => {
                first_start = first_start.max(Some(started_ago_ms));
            }
            NodeFault::OverSinceReboot | NodeFault::NotHeard => return None,
        }
    }
    Some(first_start.unwrap_or(seen.ages.phase_ms))
}

/// How the fault's start went, over all its nodes.
enum Ran {
    /// At least one node never had it.
    NotEverywhere,
    /// Every node had it at once. It began when the last one started.
    Started { started_ago_ms: u64 },
    /// It was over on some node before its time, or nobody can tell.
    Short,
}

fn ran(fault: &BTreeMap<NodeId, NodeFault>, action: &StoredFaultAction, window_ms: u64) -> Ran {
    let mut last_start = None::<u64>;
    let mut first_end = None::<u64>;
    let mut missing = fault.is_empty();
    for node in fault.values() {
        match *node {
            NodeFault::NotThere | NodeFault::NotHeard => missing = true,
            // Never missing: that would order it again.
            NodeFault::OverSinceReboot => return Ran::Short,
            NodeFault::Active { started_ago_ms } => {
                last_start = Some(last_start.map_or(started_ago_ms, |ago| ago.min(started_ago_ms)));
            }
            NodeFault::Over {
                started_ago_ms,
                ended_ago_ms,
            } => {
                last_start = Some(last_start.map_or(started_ago_ms, |ago| ago.min(started_ago_ms)));
                first_end = Some(first_end.map_or(ended_ago_ms, |ago| ago.max(ended_ago_ms)));
            }
        }
    }
    // A kill has no length, so it can't be too short.
    let short = !matches!(action, StoredFaultAction::Kill)
        && first_end.is_some_and(|end| {
            missing || last_start.is_none_or(|start| start.saturating_sub(end) < window_ms)
        });
    match last_start {
        _ if short => Ran::Short,
        Some(started_ago_ms) if !missing => Ran::Started { started_ago_ms },
        _ => Ran::NotEverywhere,
    }
}

fn span(from: u64, length_ms: u64) -> TimeSpan {
    TimeSpan {
        from_unix_ms: from,
        until_unix_ms: from + length_ms,
    }
}

/// What the leader found out about putting the change back, besides the
/// numbers. It asks before it proposes the verdict.
#[derive(Debug, Clone, Default)]
pub struct UndoChecks {
    /// A changed app that Git owns now.
    pub owned_by_git: Option<AppId>,
    /// The policy that refuses an old version, and its message.
    pub policy_refused: Option<(ShortText, ShortText)>,
}

/// What follows from the windows the leader read.
#[derive(Debug, Clone, PartialEq)]
pub enum AfterReading {
    /// A node didn't answer, and there's still time: read again.
    ReadAgain,
    /// The calm window held, and the fault is next.
    StartFault,
    /// It's over.
    Finish {
        /// The verdict and its numbers.
        findings: Box<Findings>,
        /// What to do with the change.
        undo: UndoOrder,
    },
}

/// What to do with the windows that [`Step::Read`] asked for.
///
/// `evidence.fault` is there only when the fault window ran. `ready` is the
/// measured app's state now, for an answer that no window settled.
pub fn after_reading(
    check: &CheckRecord,
    ending: &Ending,
    evidence: &Evidence,
    undo_checks: &UndoChecks,
    seen: &Seen,
) -> AfterReading {
    let judgement = match ending {
        Ending::Judge => {
            let judgement = judge(&check.bounds.plain(), evidence);
            let overdue = match check.phase {
                Phase::Calm => seen.ages.phase_ms.saturating_sub(check.window_ms),
                _ => seen.ages.phase_ms,
            };
            if answer_may_still_come(&judgement.verdict) && !seen.waited_long_enough(overdue) {
                return AfterReading::ReadAgain;
            }
            judgement
        }
        Ending::Settled(verdict, stage) => Judgement {
            verdict: verdict.clone(),
            stage: *stage,
            // Not known isn't ready: the answer then also says how to go back.
            ready: seen.ready.unwrap_or(false),
            rate_compared: false,
        },
    };
    if judgement.verdict == Verdict::Held && check.phase == Phase::Calm && check.fault.is_some() {
        return AfterReading::StartFault;
    }
    let undo = undo_order(check, &judgement, evidence, undo_checks);
    let ran = |window: &Window| Some(Measured::from(window));
    AfterReading::Finish {
        findings: Box::new(Findings {
            before: evidence.before.as_ref().and_then(ran),
            calm: check.windows.calm.and_then(|_| ran(&evidence.calm)),
            fault: evidence.fault.as_ref().and_then(|fault| ran(&fault.window)),
            judgement,
        }),
        undo,
    }
}

/// Whether the verdict is only that somebody hasn't answered.
fn answer_may_still_come(verdict: &Verdict) -> bool {
    matches!(
        verdict,
        Verdict::Inconclusive(Doubt::CountsMissing(_) | Doubt::EventsMissing(_))
    )
}

/// What to do with the change, as far as the leader can tell.
fn undo_order(
    check: &CheckRecord,
    judgement: &Judgement,
    evidence: &Evidence,
    found: &UndoChecks,
) -> UndoOrder {
    if !matches!(judgement.verdict, Verdict::Failed(_)) {
        return UndoOrder::NotDue;
    }
    if let Some(change) = check.changes.iter().find(|change| !change.before.exists()) {
        return UndoOrder::Blocked(UndoBlock::NewApp {
            app: change.app.clone(),
        });
    }
    if let Some(app) = &found.owned_by_git {
        return UndoOrder::Blocked(UndoBlock::OwnedByGit { app: app.clone() });
    }
    let old_version = compare_old_version(evidence, judgement);
    if old_version == OldVersion::AsBad {
        return UndoOrder::Blocked(UndoBlock::OldVersionAsBad);
    }
    if let Some((policy, message)) = &found.policy_refused {
        return UndoOrder::Blocked(UndoBlock::PolicyRefused {
            policy: policy.clone(),
            message: message.clone(),
        });
    }
    UndoOrder::Restore {
        old_version_was_better: old_version == OldVersion::Better,
    }
}

impl From<&Window> for Measured {
    fn from(window: &Window) -> Self {
        Measured {
            requests: window.requests.map(|counts| MeasuredRequests {
                answered: counts.answered,
                errors: counts.errors,
                abandoned: counts.abandoned,
                intercepted: counts.intercepted,
                p99: counts.p99(),
            }),
            restarts: window.restarts,
            ready: window.ready_at_end,
        }
    }
}

/// Why the council turned down an entry about a check. Nothing was changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StepRefusal {
    /// There's no such check.
    #[error("there is no check {0}")]
    Unknown(CheckId),
    /// It has moved on since the leader looked.
    #[error("check {id} is in another phase by now")]
    MovedOn {
        /// The check.
        id: CheckId,
    },
    /// Backwards, or to the end without a verdict.
    #[error("check {id} can't go there from where it is")]
    NotForward {
        /// The check.
        id: CheckId,
    },
    /// A window that had begun would be another one now.
    #[error("check {id} already has that window")]
    WindowChanged {
        /// The check.
        id: CheckId,
    },
}

impl Checks {
    /// Apply `CheckAdvance`. Two leaders' entries for one step can both be in
    /// the log, and only the first counts.
    pub fn advance(
        &mut self,
        id: CheckId,
        from: Phase,
        to: Phase,
        windows: Windows,
    ) -> Result<(), StepRefusal> {
        let check = self.in_phase(id, from)?;
        if to <= from || to == Phase::Finished {
            return Err(StepRefusal::NotForward { id });
        }
        let kept = |old: Option<TimeSpan>, new: Option<TimeSpan>| old.is_none() || old == new;
        if !(kept(check.windows.before, windows.before)
            && kept(check.windows.calm, windows.calm)
            && kept(check.windows.fault, windows.fault))
        {
            return Err(StepRefusal::WindowChanged { id });
        }
        check.phase = to;
        check.windows = windows;
        Ok(())
    }

    /// Apply `CheckFinish`, and return the changes to put back, all of them or
    /// none. `current` gives an app's revision as it is at this entry.
    pub fn finish(
        &mut self,
        id: CheckId,
        from: Phase,
        findings: Findings,
        undo: UndoOrder,
        at_unix_ms: u64,
        current: impl Fn(&AppId) -> String,
    ) -> Result<Vec<AppChange>, StepRefusal> {
        let check = self.in_phase(id, from)?;
        let (undo, put_back) = match undo {
            UndoOrder::NotDue => (Undo::NotDue, Vec::new()),
            UndoOrder::Blocked(block) => (Undo::Blocked(block), Vec::new()),
            UndoOrder::Restore {
                old_version_was_better,
            } => {
                match check
                    .changes
                    .iter()
                    .find(|change| current(&change.app) != change.after.revision)
                {
                    Some(change) => (
                        Undo::Blocked(UndoBlock::ChangedSince {
                            app: change.app.clone(),
                        }),
                        Vec::new(),
                    ),
                    None => (
                        Undo::Done {
                            old_version_was_better,
                        },
                        check.changes.clone(),
                    ),
                }
            }
        };
        check.phase = Phase::Finished;
        check.result = Some(CheckResult {
            findings,
            undo,
            at_unix_ms,
        });
        check.drop_specs();
        self.forget_oldest();
        Ok(put_back)
    }

    fn in_phase(&mut self, id: CheckId, from: Phase) -> Result<&mut CheckRecord, StepRefusal> {
        let check = self.checks.get_mut(&id).ok_or(StepRefusal::Unknown(id))?;
        if check.phase != from || from == Phase::Finished {
            return Err(StepRefusal::MovedOn { id });
        }
        Ok(check)
    }
}

#[cfg(test)]
mod tests {
    use super::super::judge::{FaultWindow, PartsPerMillion, RequestCounts};
    use super::super::record::{BoundSource, StoredBound, StoredBounds, StoredFault};
    use super::super::stopwatch::Stopwatch;
    use super::*;
    use crate::proposal::{AppRevision, Principal};
    use crate::sesame::types::{ApiRole, TokenKind};
    use proptest::prelude::*;

    const START: u64 = 1_000_000_000;
    const WINDOW: u64 = 300_000;
    const FAULT: u64 = 120_000;
    const ALLOWED: Allowed = Allowed {
        rollout_ms: 300_000,
        ready_again_ms: 60_000,
    };

    const RESTORE: UndoOrder = UndoOrder::Restore {
        old_version_was_better: true,
    };
    const UNDONE: Undo = Undo::Done {
        old_version_was_better: true,
    };

    fn web() -> AppId {
        AppId::new("web", "shop")
    }

    fn revision(image: &str) -> AppRevision {
        let spec = toml::from_str(&format!("image = \"{image}\"")).unwrap();
        AppRevision::new(Some(spec), false)
    }

    fn check(phase: Phase) -> CheckRecord {
        let calm = (phase > Phase::RollingOut).then(|| span(START + 60_000, WINDOW));
        let calm_end = calm.map_or(0, |calm| calm.until_unix_ms);
        CheckRecord {
            id: CheckId(1),
            name: "web".into(),
            app: web(),
            bounds: StoredBounds {
                error_rate_ppm: Some(StoredBound {
                    at_most: PartsPerMillion(10_000),
                    set_by: BoundSource::Change,
                }),
                ..StoredBounds::default()
            },
            window_ms: WINDOW,
            fault: Some(StoredFault {
                action: StoredFaultAction::Delay {
                    by_ms: 50,
                    from: None,
                },
                on: AppId::new("db", "shop"),
                window_ms: FAULT,
            }),
            by: Principal {
                name: "ci".into(),
                principal_id: "token:1".into(),
                kind: TokenKind::Human,
                role: ApiRole::Deployer,
            },
            proposal: None,
            changes: vec![AppChange {
                app: web(),
                before: revision("web:v7"),
                after: revision("web:v8"),
            }],
            with_volumes: Vec::new(),
            unreachable: Capped::default(),
            started_at_unix_ms: START,
            phase,
            windows: Windows {
                before: Some(span(START - WINDOW, WINDOW)),
                calm,
                fault: (phase > Phase::FaultStarting).then(|| span(calm_end + 5_000, FAULT)),
            },
            result: None,
        }
    }

    fn without_fault(phase: Phase) -> CheckRecord {
        CheckRecord {
            fault: None,
            ..check(phase)
        }
    }

    /// A leader that has led since long before the check, at `now`.
    fn seen(now: u64) -> Seen {
        Seen {
            now_unix_ms: now,
            leading_for_ms: now,
            ages: Ages::known(now - START, 0),
            rollouts: BTreeMap::from([(web(), Rollout::Ready)]),
            rollout_disturbed: Some(Vec::new()),
            ready: Some(true),
            fault: BTreeMap::from([(NodeId::new("n1"), NodeFault::NotThere)]),
            fault_refused: None,
        }
    }

    /// What a leader that saw everything happen knows about the phase's age.
    fn aged(check: &CheckRecord, seen: &Seen) -> Seen {
        let calm = check.windows.calm;
        let began = match check.phase {
            Phase::Calm => calm.unwrap().from_unix_ms,
            Phase::FaultStarting => calm.unwrap().until_unix_ms,
            Phase::Fault => check.windows.fault.unwrap().from_unix_ms,
            Phase::FaultClearing => check.windows.fault.unwrap().until_unix_ms,
            Phase::RollingOut | Phase::Finished => check.started_at_unix_ms,
        };
        Seen {
            ages: Ages::known(
                seen.now_unix_ms - check.started_at_unix_ms,
                seen.now_unix_ms.saturating_sub(began),
            ),
            ..seen.clone()
        }
    }

    fn step_at(check: &CheckRecord, allowed: Allowed, seen: &Seen) -> Step {
        next_step(check, allowed, &aged(check, seen))
    }

    /// The same moment, for a leader that has just been elected and has heard
    /// from nobody.
    fn new_leader(now: u64) -> Seen {
        Seen {
            leading_for_ms: 0,
            rollouts: BTreeMap::new(),
            rollout_disturbed: None,
            ready: None,
            fault: BTreeMap::from([(NodeId::new("n1"), NodeFault::NotHeard)]),
            ..seen(now)
        }
    }

    fn on_nodes(now: u64, nodes: &[NodeFault]) -> Seen {
        Seen {
            fault: nodes
                .iter()
                .enumerate()
                .map(|(index, fault)| (NodeId::new(format!("n{index}")), *fault))
                .collect(),
            ..seen(now)
        }
    }

    fn healthy() -> Window {
        Window {
            seconds: 300,
            requests: Some(RequestCounts {
                answered: 9_000,
                ..RequestCounts::default()
            }),
            restarts: Some(0),
            ready_at_end: true,
            ..Window::default()
        }
    }

    fn failing() -> Window {
        Window {
            requests: Some(RequestCounts {
                answered: 9_000,
                errors: 900,
                ..RequestCounts::default()
            }),
            ..healthy()
        }
    }

    fn silent() -> Window {
        Window {
            requests: None,
            counts_missing_from: vec![NodeId::new("n1")],
            ..healthy()
        }
    }

    fn evidence(before: Window, calm: Window) -> Evidence {
        Evidence {
            before: Some(before),
            calm,
            fault: None,
        }
    }

    fn doubt_of(step: &Step) -> Option<&Doubt> {
        match step {
            Step::Read(Ending::Settled(Verdict::Inconclusive(doubt), _)) => Some(doubt),
            _ => None,
        }
    }

    // A change of leader.

    /// Silence is all a new leader has, and it mustn't undo a good change or
    /// run a fault twice.
    #[test]
    fn a_new_leader_that_has_heard_nobody_only_waits() {
        for (phase, now) in [
            (Phase::RollingOut, START + 10_000),
            // The rollout's time ran out while nobody led.
            (Phase::RollingOut, START + 20 * 60_000),
            (Phase::FaultStarting, START + 365_000),
            (Phase::FaultStarting, START + 20 * 60_000),
            (Phase::FaultClearing, START + 490_000),
            (Phase::FaultClearing, START + 20 * 60_000),
        ] {
            let step = step_at(&check(phase), ALLOWED, &new_leader(now));
            assert_eq!(step, Step::Wait, "{phase:?} at {now}");
        }
    }

    #[test]
    fn a_rollout_that_got_there_while_nobody_led_still_gets_its_window() {
        let now = START + 20 * 60_000;
        assert_eq!(
            step_at(&check(Phase::RollingOut), ALLOWED, &seen(now)),
            Step::Advance {
                to: Phase::Calm,
                windows: Windows {
                    calm: Some(span(now, WINDOW)),
                    ..check(Phase::RollingOut).windows
                },
            }
        );
    }

    #[test]
    fn a_new_leader_finds_the_fault_its_predecessor_ordered() {
        let check = check(Phase::FaultStarting);
        let now = check.windows.calm.unwrap().until_unix_ms + 30_000;
        let active = NodeFault::Active {
            started_ago_ms: 25_000,
        };
        let Step::Advance { to, windows } = step_at(&check, ALLOWED, &on_nodes(now, &[active]))
        else {
            panic!("it should move on")
        };
        assert_eq!(to, Phase::Fault);
        // From when it began, not from when this leader found it.
        assert_eq!(windows.fault, Some(span(now - 25_000, FAULT)));
    }

    #[test]
    fn a_fault_that_reached_only_some_nodes_is_ordered_again() {
        let check = check(Phase::FaultStarting);
        let now = check.windows.calm.unwrap().until_unix_ms + 2_000;
        let active = |started_ago_ms| NodeFault::Active { started_ago_ms };
        let partly = on_nodes(now, &[active(1_500), NodeFault::NotThere]);
        assert_eq!(step_at(&check, ALLOWED, &partly), Step::OrderFault);

        // Its window begins when the last node has it.
        let all = on_nodes(now, &[active(1_500), active(200)]);
        let Step::Advance { windows, .. } = step_at(&check, ALLOWED, &all) else {
            panic!("it should move on")
        };
        assert_eq!(windows.fault, Some(span(now - 200, FAULT)));
    }

    /// The order went out, its leader died, and the fault ran its course.
    #[test]
    fn a_fault_that_ran_while_nobody_led_is_judged_if_it_ran_long_enough() {
        let check = check(Phase::FaultStarting);
        let now = check.windows.calm.unwrap().until_unix_ms + 10 * 60_000;
        let over = |lasted| NodeFault::Over {
            started_ago_ms: 590_000,
            ended_ago_ms: 590_000 - lasted,
        };
        let whole = step_at(&check, ALLOWED, &on_nodes(now, &[over(FAULT + 30_000)]));
        assert!(
            matches!(
                whole,
                Step::Advance {
                    to: Phase::Fault,
                    ..
                }
            ),
            "{whole:?}"
        );
        let short = step_at(&check, ALLOWED, &on_nodes(now, &[over(FAULT - 1)]));
        assert_eq!(doubt_of(&short), Some(&Doubt::FaultEndedEarly));
    }

    /// Ordering it on the second node now would break something for nothing:
    /// the two never have it at once.
    #[test]
    fn a_fault_that_is_over_on_one_node_isnt_started_on_another() {
        let check = check(Phase::FaultStarting);
        let now = check.windows.calm.unwrap().until_unix_ms + 50_000;
        let over = NodeFault::Over {
            started_ago_ms: FAULT + 40_000,
            ended_ago_ms: 1_000,
        };
        let step = step_at(
            &check,
            ALLOWED,
            &on_nodes(now, &[over, NodeFault::NotThere]),
        );
        assert_eq!(doubt_of(&step), Some(&Doubt::FaultEndedEarly));
    }

    #[test]
    fn a_node_that_lost_the_fault_ends_the_check_and_the_others_are_cleared_first() {
        let check = check(Phase::FaultStarting);
        let now = check.windows.calm.unwrap().until_unix_ms + 40_000;
        let gone = NodeFault::Over {
            started_ago_ms: 30_000,
            ended_ago_ms: 10_000,
        };
        let active = NodeFault::Active {
            started_ago_ms: 30_000,
        };
        let some = on_nodes(now, &[gone, active]);
        assert_eq!(step_at(&check, ALLOWED, &some), Step::ClearFault);
        let none = on_nodes(now, &[gone, gone]);
        assert_eq!(
            doubt_of(&step_at(&check, ALLOWED, &none)),
            Some(&Doubt::FaultEndedEarly)
        );
    }

    /// It had the fault and can't say for how long, or since when. Ordering it
    /// again would break the node a second time.
    #[test]
    fn a_node_that_rebooted_ends_the_check_and_never_gets_the_fault_again() {
        let active = NodeFault::Active {
            started_ago_ms: 30_000,
        };
        for phase in [Phase::FaultStarting, Phase::FaultClearing] {
            let check = check(phase);
            let now = check.windows.calm.unwrap().until_unix_ms + 40_000;
            let with = |other| on_nodes(now, &[NodeFault::OverSinceReboot, other]);
            assert_eq!(step_at(&check, ALLOWED, &with(active)), Step::ClearFault);

            let others = match phase {
                Phase::FaultStarting => vec![NodeFault::OverSinceReboot, NodeFault::NotThere],
                _ => vec![NodeFault::OverSinceReboot],
            };
            for other in others {
                let seen = with(other);
                let step = step_at(&check, ALLOWED, &seen);
                assert_eq!(doubt_of(&step), Some(&Doubt::FaultEndedEarly), "{other:?}");
            }
        }
    }

    #[test]
    fn the_calm_windows_end_isnt_guessed_from_the_other_nodes() {
        let check = check(Phase::FaultClearing);
        let over = NodeFault::Over {
            started_ago_ms: 90_000,
            ended_ago_ms: 10_000,
        };
        for cant_say in [NodeFault::OverSinceReboot, NodeFault::NotHeard] {
            let seen = on_nodes(START, &[over, cant_say]);
            let lie = windows_ago(&check, &seen);
            assert_eq!((lie.calm, lie.fault), (None, None), "{cant_say:?}");
        }
        assert!(
            windows_ago(&check, &on_nodes(START, &[over]))
                .calm
                .is_some()
        );
    }

    #[test]
    fn a_window_that_ended_with_no_leader_is_judged_late_but_not_too_late() {
        let check = without_fault(Phase::Calm);
        let end = check.windows.calm.unwrap().until_unix_ms;
        assert_eq!(step_at(&check, ALLOWED, &seen(end - 1)), Step::Wait);
        for now in [end, end + JUDGED_WITHIN_MS] {
            let step = step_at(&check, ALLOWED, &new_leader(now));
            assert_eq!(step, Step::Read(Ending::Judge), "at {now}");
        }
        let step = step_at(&check, ALLOWED, &new_leader(end + JUDGED_WITHIN_MS + 1));
        assert_eq!(doubt_of(&step), Some(&Doubt::JudgedTooLate));
    }

    /// The clock of the leader before it was ten minutes off, or its own is.
    #[test]
    fn a_leaders_clock_doesnt_end_a_window() {
        for phase in [
            Phase::RollingOut,
            Phase::Calm,
            Phase::FaultStarting,
            Phase::Fault,
            Phase::FaultClearing,
        ] {
            let check = check(phase);
            let right = Seen {
                rollouts: BTreeMap::from([(web(), Rollout::Running)]),
                ages: Ages::known(1_000, 1_000),
                ..new_leader(START + 1_000)
            };
            let ahead = Seen {
                now_unix_ms: right.now_unix_ms + 10 * 60_000,
                ..right.clone()
            };
            assert_eq!(next_step(&check, ALLOWED, &right), Step::Wait, "{phase:?}");
            assert_eq!(next_step(&check, ALLOWED, &ahead), Step::Wait, "{phase:?}");
        }
    }

    /// The leader before it had restarted, took the phase for a young one and
    /// ordered the fault.
    #[test]
    fn a_leader_that_finds_an_old_check_still_clears_its_fault_first() {
        let check = check(Phase::FaultStarting);
        let active = NodeFault::Active {
            started_ago_ms: 20_000,
        };
        let old = 2 * JUDGED_WITHIN_MS + 1;
        let led_for = |leading_for_ms| Seen {
            leading_for_ms,
            ages: Ages::known(old + 400_000, old),
            ..on_nodes(START + old + 400_000, &[active])
        };
        assert_eq!(
            next_step(&check, ALLOWED, &led_for(15_000)),
            Step::ClearFault
        );
        // A node that never lets go doesn't hold the check for ever.
        let expired = ANSWERED_WITHIN_MS + FAULT + FAULT_EXPIRES_AFTER_MS;
        assert_eq!(
            doubt_of(&next_step(&check, ALLOWED, &led_for(expired))),
            Some(&Doubt::JudgedTooLate)
        );
    }

    /// It knows that the app has been calm since it started, and no more.
    #[test]
    fn a_leader_that_restarted_waits_for_a_whole_window_of_its_own() {
        let check = check(Phase::Calm);
        let restarted = |phase_ms| Seen {
            ages: Ages::at_least(phase_ms, phase_ms),
            ..seen(START + 20 * 60_000)
        };
        let step = next_step(&check, ALLOWED, &restarted(WINDOW - 1));
        assert_eq!(step, Step::Wait);
        let seen = restarted(WINDOW + 2_000);
        assert_eq!(next_step(&check, ALLOWED, &seen), Step::Read(Ending::Judge));
        assert_eq!(
            windows_ago(&check, &seen),
            WindowsAgo {
                before: None,
                calm: Some(Ago {
                    from_ms: WINDOW + 2_000,
                    until_ms: 2_000,
                }),
                fault: None,
            }
        );
    }

    #[test]
    fn the_windows_lie_before_the_change_before_the_fault_and_within_it() {
        let node = |started_ago_ms, ended_ago_ms| NodeFault::Over {
            started_ago_ms,
            ended_ago_ms,
        };
        let check = check(Phase::FaultClearing);
        let seen = Seen {
            ages: Ages::known(600_000, 5_000),
            // One node had it four seconds before the other.
            ..on_nodes(
                START + 600_000,
                &[node(FAULT + 14_000, 3_000), node(FAULT + 10_000, 2_000)],
            )
        };
        assert_eq!(
            windows_ago(&check, &seen),
            WindowsAgo {
                before: Some(Ago {
                    from_ms: 600_000 + WINDOW,
                    until_ms: 600_000,
                }),
                calm: Some(Ago {
                    from_ms: FAULT + 14_000 + WINDOW,
                    until_ms: FAULT + 14_000,
                }),
                fault: Some(Ago {
                    from_ms: FAULT + 10_000,
                    until_ms: 10_000,
                }),
            }
        );
    }

    /// Two leaders took the same step, and both entries are in the log.
    #[test]
    fn the_second_of_two_leaders_entries_changes_nothing() {
        let mut checks = Checks::default();
        checks.checks.insert(CheckId(1), check(Phase::RollingOut));
        let windows = |from| Windows {
            calm: Some(span(from, WINDOW)),
            ..check(Phase::RollingOut).windows
        };
        let id = CheckId(1);
        checks
            .advance(id, Phase::RollingOut, Phase::Calm, windows(START + 1))
            .unwrap();
        let after_first = checks.clone();
        assert_eq!(
            checks.advance(id, Phase::RollingOut, Phase::Calm, windows(START + 9)),
            Err(StepRefusal::MovedOn { id })
        );
        assert_eq!(
            checks.advance(id, Phase::Calm, Phase::FaultStarting, windows(START + 9)),
            Err(StepRefusal::WindowChanged { id })
        );
        assert_eq!(
            checks.advance(id, Phase::Calm, Phase::RollingOut, windows(START + 1)),
            Err(StepRefusal::NotForward { id })
        );
        assert_eq!(
            checks.advance(id, Phase::Calm, Phase::Finished, windows(START + 1)),
            Err(StepRefusal::NotForward { id })
        );
        assert_eq!(checks, after_first);
    }

    // The rollout.

    #[test]
    fn a_failed_rollout_ends_the_check_at_once_and_a_slow_one_when_its_time_is_up() {
        let check = check(Phase::RollingOut);
        let at = |now, rollout| {
            let seen = Seen {
                rollouts: BTreeMap::from([(web(), rollout)]),
                ..seen(now)
            };
            step_at(&check, ALLOWED, &seen)
        };
        let ends_with = |failure| {
            Step::Read(Ending::Settled(
                Verdict::Failed(vec![failure]),
                Stage::Rollout,
            ))
        };
        assert_eq!(
            at(START + 1_000, Rollout::Failed),
            ends_with(Failure::RolloutFailed { app: web() })
        );
        let deadline = START + ALLOWED.rollout_ms;
        assert_eq!(at(deadline - 1, Rollout::Running), Step::Wait);
        assert_eq!(
            at(deadline, Rollout::Running),
            ends_with(Failure::RolloutTimedOut { app: web() })
        );
    }

    #[test]
    fn a_rollout_that_something_else_disturbed_isnt_the_changes_fault() {
        let check = check(Phase::RollingOut);
        let at = |now, rollout, disturbed: Option<Disturbance>| {
            let seen = Seen {
                rollouts: BTreeMap::from([(web(), rollout)]),
                rollout_disturbed: Some(disturbed.into_iter().collect()),
                ..seen(now)
            };
            step_at(&check, ALLOWED, &seen)
        };
        let deadline = START + ALLOWED.rollout_ms;
        let moved = Disturbance::Moved { app: web() };
        let disturbed =
            |what: &Disturbance| Doubt::Disturbed(Capped::of(std::slice::from_ref(what)));
        // A node died. The app may still get there, and then it counts.
        for (now, rollout) in [
            (START + 1_000, Rollout::Failed),
            (deadline, Rollout::Running),
        ] {
            let step = at(now, rollout, Some(moved.clone()));
            assert_eq!(doubt_of(&step), Some(&disturbed(&moved)), "{rollout:?}");
        }
        assert_eq!(
            at(deadline - 1, Rollout::Running, Some(moved.clone())),
            Step::Wait
        );
        let step = at(START + 9_000, Rollout::Ready, Some(moved));
        assert!(matches!(
            step,
            Step::Advance {
                to: Phase::Calm,
                ..
            }
        ));
        // Somebody changed it again, so there's nothing left to wait for.
        for what in [
            Disturbance::SpecChanged { app: web() },
            Disturbance::Stopped { app: web() },
            Disturbance::Deleted { app: web() },
        ] {
            let step = at(START + 1_000, Rollout::Running, Some(what.clone()));
            assert_eq!(doubt_of(&step), Some(&disturbed(&what)));
        }
    }

    #[test]
    fn a_rollout_isnt_blamed_before_the_leader_knows_what_else_happened() {
        let check = check(Phase::RollingOut);
        let at = |now| Seen {
            rollouts: BTreeMap::from([(web(), Rollout::Failed)]),
            rollout_disturbed: None,
            ..seen(now)
        };
        assert_eq!(step_at(&check, ALLOWED, &at(START + 1_000)), Step::Wait);
        let late = START + ALLOWED.rollout_ms + JUDGED_WITHIN_MS + 1;
        assert_eq!(
            doubt_of(&step_at(&check, ALLOWED, &at(late))),
            Some(&Doubt::JudgedTooLate)
        );
    }

    // The fault.

    #[test]
    fn a_refused_fault_is_cleared_where_it_did_start_before_the_check_ends() {
        let check = check(Phase::FaultStarting);
        let now = check.windows.calm.unwrap().until_unix_ms + 3_000;
        let refused = |node| Seen {
            fault_refused: Some(ShortText::new("no fault opt-in")),
            ..on_nodes(now, &[node, NodeFault::NotThere])
        };
        let active = NodeFault::Active {
            started_ago_ms: 1_000,
        };
        assert_eq!(step_at(&check, ALLOWED, &refused(active)), Step::ClearFault);
        assert_eq!(
            doubt_of(&step_at(&check, ALLOWED, &refused(NodeFault::NotThere))),
            Some(&Doubt::FaultRefused {
                reason: ShortText::new("no fault opt-in")
            })
        );
    }

    /// It may have the fault, so the answer waits until that has run out.
    #[test]
    fn a_node_that_stays_silent_holds_the_answer_until_its_fault_has_expired() {
        let check = check(Phase::FaultStarting);
        let due = check.windows.calm.unwrap().until_unix_ms;
        let expired = due + ANSWERED_WITHIN_MS + FAULT + FAULT_EXPIRES_AFTER_MS;
        let silent = |now| on_nodes(now, &[NodeFault::NotHeard]);
        assert_eq!(step_at(&check, ALLOWED, &silent(expired - 1)), Step::Wait);
        assert!(matches!(
            doubt_of(&step_at(&check, ALLOWED, &silent(expired))),
            Some(Doubt::EventsMissing(_))
        ));
    }

    #[test]
    fn the_fault_is_cleared_before_the_verdict_and_the_app_gets_time_to_come_back() {
        let check = check(Phase::FaultClearing);
        let end = check.windows.fault.unwrap().until_unix_ms;
        let active = NodeFault::Active {
            started_ago_ms: FAULT + 1_000,
        };
        let now = end + 1_000;
        assert_eq!(
            step_at(&check, ALLOWED, &on_nodes(now, &[active])),
            Step::ClearFault
        );
        let cleared = |now: u64, ready| Seen {
            ready,
            ..on_nodes(
                now,
                &[NodeFault::Over {
                    started_ago_ms: now - end + FAULT,
                    ended_ago_ms: now - end - 1_000,
                }],
            )
        };
        let judge = Step::Read(Ending::Judge);
        assert_eq!(step_at(&check, ALLOWED, &cleared(now, Some(true))), judge);
        let last = end + FAULT_EXPIRES_AFTER_MS + ALLOWED.ready_again_ms;
        for (now, ready, expected) in [
            (last - 1, Some(false), Step::Wait),
            (last, Some(false), judge),
            (last, None, Step::Wait),
        ] {
            let step = step_at(&check, ALLOWED, &cleared(now, ready));
            assert_eq!(step, expected, "{ready:?} at {now}");
        }
    }

    #[test]
    fn a_fault_that_stopped_before_its_window_did_proves_nothing() {
        let mut check = check(Phase::FaultClearing);
        let end = check.windows.fault.unwrap().until_unix_ms;
        let seen = on_nodes(
            end + 2_000,
            &[NodeFault::Over {
                started_ago_ms: FAULT + 2_000,
                ended_ago_ms: 2_001,
            }],
        );
        assert_eq!(
            doubt_of(&step_at(&check, ALLOWED, &seen)),
            Some(&Doubt::FaultEndedEarly)
        );
        // A kill is over at once, and that's all it's meant to be.
        check.fault.as_mut().unwrap().action = StoredFaultAction::Kill;
        assert_eq!(step_at(&check, ALLOWED, &seen), Step::Read(Ending::Judge));
    }

    // After the windows are read.

    fn read(check: &CheckRecord, evidence: &Evidence, seen: &Seen) -> AfterReading {
        after_reading(
            check,
            &Ending::Judge,
            evidence,
            &UndoChecks::default(),
            &aged(check, seen),
        )
    }

    fn undo_of(after: AfterReading) -> UndoOrder {
        match after {
            AfterReading::Finish { undo, .. } => undo,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_calm_window_that_held_starts_the_fault_or_ends_the_check() {
        let now = START + 400_000;
        let good = evidence(healthy(), healthy());
        assert_eq!(
            read(&check(Phase::Calm), &good, &seen(now)),
            AfterReading::StartFault
        );
        assert_eq!(
            undo_of(read(&without_fault(Phase::Calm), &good, &seen(now))),
            UndoOrder::NotDue
        );
        // A broken one never gets to the fault.
        let bad = evidence(healthy(), failing());
        assert_eq!(
            undo_of(read(&check(Phase::Calm), &bad, &seen(now))),
            RESTORE
        );
    }

    #[test]
    fn a_missing_answer_is_asked_for_again_and_a_new_leader_gets_its_own_time() {
        let check = without_fault(Phase::Calm);
        let end = check.windows.calm.unwrap().until_unix_ms;
        let missing = evidence(healthy(), silent());
        let again = |seen: &Seen| read(&check, &missing, seen) == AfterReading::ReadAgain;
        assert!(again(&seen(end + ANSWERED_WITHIN_MS - 1)));
        assert!(!again(&seen(end + ANSWERED_WITHIN_MS)));
        assert!(again(&new_leader(end + 30 * 60_000)));
    }

    #[test]
    fn the_undo_is_held_back_for_each_reason_and_says_which() {
        let check = without_fault(Phase::Calm);
        let now = START + 500_000;
        let bad = evidence(healthy(), failing());
        let with = |found: UndoChecks, evidence: &Evidence, check: &CheckRecord| {
            undo_of(after_reading(
                check,
                &Ending::Judge,
                evidence,
                &found,
                &seen(now),
            ))
        };
        let none = UndoChecks::default;
        assert_eq!(with(none(), &bad, &check), RESTORE);
        assert_eq!(
            with(none(), &evidence(failing(), failing()), &check),
            UndoOrder::Blocked(UndoBlock::OldVersionAsBad)
        );
        // A leader that can't find the window before still undoes, and says so.
        let unknown = Evidence {
            before: None,
            ..bad.clone()
        };
        assert_eq!(
            with(none(), &unknown, &check),
            UndoOrder::Restore {
                old_version_was_better: false,
            }
        );
        let git = UndoChecks {
            owned_by_git: Some(web()),
            ..none()
        };
        assert_eq!(
            with(git, &bad, &check),
            UndoOrder::Blocked(UndoBlock::OwnedByGit { app: web() })
        );
        let text = ShortText::new;
        let policy = UndoChecks {
            policy_refused: Some((text("no-latest"), text("pin the image"))),
            ..none()
        };
        assert_eq!(
            with(policy, &bad, &check),
            UndoOrder::Blocked(UndoBlock::PolicyRefused {
                policy: text("no-latest"),
                message: text("pin the image"),
            })
        );
        let mut new_app = check.clone();
        new_app.changes[0].before = AppRevision::new(None, false);
        let no_before = Evidence {
            before: None,
            ..bad.clone()
        };
        assert_eq!(
            with(none(), &no_before, &new_app),
            UndoOrder::Blocked(UndoBlock::NewApp { app: web() })
        );
    }

    /// A failed rollout has no calm window, so the answer shows none.
    #[test]
    fn a_failed_rollout_is_undone_and_shows_only_the_window_before() {
        let failed = Ending::Settled(
            Verdict::Failed(vec![Failure::RolloutFailed { app: web() }]),
            Stage::Rollout,
        );
        let AfterReading::Finish { findings, undo } = after_reading(
            &check(Phase::RollingOut),
            &failed,
            &evidence(healthy(), Window::default()),
            &UndoChecks::default(),
            &seen(START + 1_000),
        ) else {
            panic!("it should end")
        };
        assert_eq!(undo, RESTORE);
        assert!(findings.before.is_some());
        assert_eq!((findings.calm, findings.fault), (None, None));
    }

    // The last entry.

    fn findings(verdict: Verdict) -> Findings {
        Findings {
            judgement: Judgement {
                verdict,
                stage: Stage::Calm,
                ready: true,
                rate_compared: true,
            },
            before: None,
            calm: None,
            fault: None,
        }
    }

    fn two_apps() -> Checks {
        let mut record = without_fault(Phase::Calm);
        record.changes.push(AppChange {
            app: AppId::new("db", "shop"),
            before: revision("db:v1"),
            after: revision("db:v2"),
        });
        Checks {
            checks: BTreeMap::from([(CheckId(1), record)]),
            last_id: 1,
        }
    }

    #[test]
    fn the_verdict_puts_back_every_app_or_none() {
        let failed = || findings(Verdict::Failed(vec![Failure::NotReady]));
        let finish = |checks: &mut Checks, db: &str| {
            let db = revision(db).revision;
            let put_back = checks.finish(
                CheckId(1),
                Phase::Calm,
                failed(),
                RESTORE,
                START,
                |app| match app.name.as_str() {
                    "db" => db.clone(),
                    _ => revision("web:v8").revision,
                },
            );
            let record = &checks.checks[&CheckId(1)];
            (put_back.unwrap(), record.clone())
        };

        let (put_back, record) = finish(&mut two_apps(), "db:v2");
        assert_eq!(
            put_back.iter().map(|c| &c.before).collect::<Vec<_>>(),
            [&revision("web:v7"), &revision("db:v1")]
        );
        assert_eq!(record.phase, Phase::Finished);
        assert_eq!(record.result.unwrap().undo, UNDONE);
        assert!(record.changes.iter().all(|c| c.before.spec.is_none()));

        // Someone has changed `db` again, so `web` stays as well.
        let (put_back, record) = finish(&mut two_apps(), "db:v3");
        assert!(put_back.is_empty());
        assert_eq!(
            record.result.unwrap().undo,
            Undo::Blocked(UndoBlock::ChangedSince {
                app: AppId::new("db", "shop")
            })
        );
    }

    #[test]
    fn a_second_verdict_changes_nothing() {
        let mut checks = two_apps();
        let mut finish = |from, undo| {
            checks
                .finish(
                    CheckId(1),
                    from,
                    findings(Verdict::Held),
                    undo,
                    START,
                    |_| String::new(),
                )
                .map(|put_back| put_back.len())
        };
        assert_eq!(finish(Phase::Calm, UndoOrder::NotDue), Ok(0));
        let moved_on = Err(StepRefusal::MovedOn { id: CheckId(1) });
        assert_eq!(finish(Phase::Calm, RESTORE), moved_on);
        assert_eq!(finish(Phase::Finished, RESTORE), moved_on);
    }

    // Whole checks, with leaders that come and go.

    /// A node's half of a fault, by true time.
    #[derive(Debug, Clone, Copy, Default)]
    struct Node {
        started: Option<u64>,
        ended: Option<u64>,
        silent_until: u64,
        starts: u32,
        /// The machine rebooted after the fault had started.
        rebooted_since: bool,
        /// The newest leader that has asked it. It obeys no older one.
        term: u64,
    }

    /// A council member, which may lead. Times are true ones.
    #[derive(Debug, Default)]
    struct Member {
        /// How far its clock is ahead.
        clock_ahead_ms: u64,
        stopwatch: Stopwatch,
        /// It hears of nothing until then.
        cut_off_until: u64,
    }

    /// A leader, and what it knows of the council's state.
    #[derive(Debug, Clone)]
    struct Leader {
        member: usize,
        term: u64,
        since: u64,
        /// Set once somebody else was elected. It doesn't know yet, and stops
        /// at this time at the latest.
        deposed: Option<(Checks, u64)>,
    }

    impl Node {
        fn says(&mut self, now: u64) -> NodeFault {
            // It runs out by itself, asked or not.
            if let (Some(started), None) = (self.started, self.ended) {
                let end = started + FAULT + FAULT_EXPIRES_AFTER_MS;
                if now >= end {
                    self.ended = Some(end);
                }
            }
            if now < self.silent_until {
                return NodeFault::NotHeard;
            }
            if self.rebooted_since {
                return NodeFault::OverSinceReboot;
            }
            match (self.started, self.ended) {
                (None, _) => NodeFault::NotThere,
                (Some(started), None) => NodeFault::Active {
                    started_ago_ms: now - started,
                },
                (Some(started), Some(ended)) => NodeFault::Over {
                    started_ago_ms: now - started,
                    ended_ago_ms: now - ended,
                },
            }
        }
    }

    /// The next member that's in touch, or the same one again. It has the
    /// whole log before it leads.
    fn next_leader(old: &Leader, members: &mut [Member; 3], checks: &Checks, now: u64) -> Leader {
        let member = (1..=3)
            .map(|step| (old.member + step) % 3)
            .find(|member| now >= members[*member].cut_off_until)
            .unwrap_or(old.member);
        let in_step = members[member].cut_off_until == 0;
        members[member].cut_off_until = 0;
        members[member].stopwatch.observe(checks, in_step, now);
        Leader {
            member,
            term: old.term + 1,
            since: now,
            deposed: None,
        }
    }

    /// What goes wrong in one tick.
    #[derive(Debug, Clone, Copy)]
    enum Trouble {
        Nothing,
        /// A new leader, which has heard from nobody for a few seconds.
        Election,
        /// The same, and the old one goes on for this many seconds.
        TwoLeaders(u64),
        /// A member's Bun restarts, and its stopwatch with it.
        MemberRestarts(usize),
        /// A member loses touch for this many seconds.
        CutOff(usize, u64),
        /// The leader acts and dies before it can record anything.
        DiesAfterActing,
        /// Nobody leads for this many minutes.
        NoLeader(u64),
        /// The same, and this member restarts at the end of it.
        PowerCut(u64, usize),
        /// A node falls silent for this many seconds.
        Silent(usize, u64),
        /// A node's Bun restarts, which ends its fault.
        Restarts(usize),
        /// A node's machine reboots, and is silent for this many seconds.
        Reboots(usize, u64),
        /// Whatever a leader tells this node now gets lost.
        OrderLost(usize),
        /// From now on the cluster's rules refuse the fault.
        FaultRefused,
        /// A machine dies, and the rollout takes this many seconds longer.
        MachineDies(u64),
        /// Somebody changes the app again.
        ChangedAgain,
    }

    fn trouble() -> impl Strategy<Value = Trouble> {
        prop_oneof![
            20 => Just(Trouble::Nothing),
            2 => Just(Trouble::Election),
            2 => (1_u64..60).prop_map(Trouble::TwoLeaders),
            1 => (0_usize..3).prop_map(Trouble::MemberRestarts),
            1 => (0_usize..3, 1_u64..400).prop_map(|(m, s)| Trouble::CutOff(m, s)),
            2 => Just(Trouble::DiesAfterActing),
            1 => (1_u64..90).prop_map(Trouble::NoLeader),
            1 => (0_usize..2, 1_u64..400).prop_map(|(n, s)| Trouble::Silent(n, s)),
            1 => (0_usize..2).prop_map(Trouble::Restarts),
            1 => (0_usize..2, 1_u64..120).prop_map(|(n, s)| Trouble::Reboots(n, s)),
            1 => (0_usize..2).prop_map(Trouble::OrderLost),
            1 => Just(Trouble::FaultRefused),
            1 => (1_u64..900).prop_map(Trouble::MachineDies),
            1 => Just(Trouble::ChangedAgain),
        ]
    }

    /// Troubles for the minutes around the fault, where a leader that knows
    /// too little does harm: long times without one, restarts, and changes.
    fn trouble_near_the_fault() -> impl Strategy<Value = Trouble> {
        prop_oneof![
            6 => Just(Trouble::Nothing),
            3 => Just(Trouble::Election),
            2 => (20_u64..90).prop_map(Trouble::NoLeader),
            4 => (20_u64..90, 0_usize..3).prop_map(|(t, m)| Trouble::PowerCut(t, m)),
            2 => (1_u64..60).prop_map(Trouble::TwoLeaders),
            1 => (0_usize..3, 1_u64..400).prop_map(|(m, s)| Trouble::CutOff(m, s)),
            1 => Just(Trouble::DiesAfterActing),
            1 => (0_usize..2, 1_u64..400).prop_map(|(n, s)| Trouble::Silent(n, s)),
            1 => (0_usize..2).prop_map(Trouble::Restarts),
            1 => (0_usize..2, 1_u64..120).prop_map(|(n, s)| Trouble::Reboots(n, s)),
            2 => (0_usize..2).prop_map(Trouble::OrderLost),
            1 => Just(Trouble::FaultRefused),
        ]
    }

    /// Ticks until the calm window ends, for an app that's ready at once.
    const CALM_TICKS: usize = 62;

    /// The troubles, and how long the app takes to get ready. Most courses are
    /// quiet until the fault is due; the others have trouble anywhere.
    fn course() -> impl Strategy<Value = (Vec<Trouble>, u64)> {
        prop_oneof![
            1 => (prop::collection::vec(trouble(), 0..200), 0_u64..250_000),
            3 => prop::collection::vec(trouble_near_the_fault(), 1..40).prop_map(|near| {
                ([vec![Trouble::Nothing; CALM_TICKS], near].concat(), 0)
            }),
        ]
    }

    /// Run one check through `troubles`, one every five seconds, and then in
    /// peace until it ends.
    fn run_course(
        troubles: &[Trouble],
        ready_after: u64,
        clocks_ahead: [u64; 3],
    ) -> Result<(), TestCaseError> {
        let mut checks = Checks::default();
        let id = CheckId(1);
        let mut members = clocks_ahead.map(|clock_ahead_ms| Member {
            clock_ahead_ms,
            ..Member::default()
        });
        for member in &mut members {
            member.stopwatch.observe(&checks, true, START);
        }
        checks.checks.insert(id, check(Phase::RollingOut));
        let mut nodes = [Node::default(); 2];
        let mut now = START;
        let mut calm_since = None;
        let mut ready_after = ready_after;
        let mut disturbed = Vec::new();
        let mut revision_now = revision("web:v8").revision;
        let mut leader = Leader {
            member: 0,
            term: 1,
            since: 0,
            deposed: None,
        };
        let mut old_leader = None::<Leader>;
        let mut troubles = troubles.iter().copied();
        let limit = START + 24 * 60 * 60 * 1000;
        let mut refused = None;
        // A leader that has lost may still be at work after the verdict.
        while checks.checks[&id].phase != Phase::Finished || old_leader.is_some() {
            // Entries reach the members within a second.
            for member in &mut members {
                if now >= member.cut_off_until {
                    let in_step = member.cut_off_until == 0;
                    member.stopwatch.observe(&checks, in_step, now + 1_000);
                    member.cut_off_until = 0;
                }
            }
            now += 5_000;
            prop_assert!(now < limit, "never ended: {:?}", checks.checks[&id].phase);
            let finished = checks.checks[&id].phase == Phase::Finished;
            let trouble = troubles
                .next()
                .filter(|_| !finished)
                .unwrap_or(Trouble::Nothing);
            let mut order_lost = None;
            let mut dies = false;
            let mut elect = false;
            match trouble {
                Trouble::Nothing => {}
                Trouble::Election => elect = true,
                Trouble::TwoLeaders(seconds) => {
                    old_leader = Some(Leader {
                        deposed: Some((checks.clone(), now + seconds * 1_000)),
                        ..leader.clone()
                    });
                    members[leader.member].cut_off_until = now + seconds * 1_000;
                    elect = true;
                }
                Trouble::MemberRestarts(member) => {
                    members[member].stopwatch = Stopwatch::default();
                    members[member].stopwatch.observe(&checks, false, now);
                    elect = leader.member == member;
                }
                Trouble::CutOff(member, seconds) => {
                    members[member].cut_off_until = now + seconds * 1_000;
                    elect = leader.member == member;
                }
                Trouble::DiesAfterActing => dies = true,
                Trouble::OrderLost(node) => order_lost = Some(node),
                Trouble::FaultRefused => refused = Some(ShortText::new("no fault opt-in")),
                Trouble::NoLeader(minutes) => {
                    now += minutes * 60_000;
                    elect = true;
                }
                Trouble::PowerCut(minutes, member) => {
                    now += minutes * 60_000;
                    members[member].stopwatch = Stopwatch::default();
                    members[member].stopwatch.observe(&checks, false, now);
                    elect = true;
                }
                Trouble::Silent(node, seconds) => {
                    nodes[node].silent_until = now + seconds * 1_000;
                }
                Trouble::MachineDies(seconds) => {
                    ready_after += seconds * 1_000;
                    disturbed.push(Disturbance::Moved { app: web() });
                }
                Trouble::ChangedAgain => {
                    revision_now = revision("web:v9").revision;
                    disturbed.push(Disturbance::SpecChanged { app: web() });
                }
                Trouble::Restarts(node) => {
                    nodes[node].says(now);
                    if nodes[node].started.is_some() && nodes[node].ended.is_none() {
                        nodes[node].ended = Some(now);
                    }
                }
                Trouble::Reboots(node, seconds) => {
                    let node = &mut nodes[node];
                    node.says(now);
                    node.silent_until = now + seconds * 1_000;
                    if node.started.is_some() {
                        node.rebooted_since = true;
                        node.ended = node.ended.or(Some(now));
                    }
                }
            }
            if elect {
                leader = next_leader(&leader, &mut members, &checks, now);
            }
            old_leader = old_leader
                .filter(|old| old.deposed.as_ref().is_some_and(|(_, until)| now < *until));
            // The one that has lost goes last: it may undo what the new
            // one just saw.
            for acting in [Some(leader.clone()), old_leader.clone()]
                .into_iter()
                .flatten()
            {
                let stale = acting.deposed.is_some();
                let known = acting.deposed.as_ref().map_or(&checks, |(known, _)| known);
                let record = known.checks[&id].clone();
                let Some(ages) = members[acting.member].stopwatch.ages(&record, now) else {
                    continue;
                };
                let informed = now >= acting.since + 10_000;
                let mut fault = BTreeMap::new();
                for (index, node) in nodes.iter_mut().enumerate() {
                    let says = node.says(now);
                    let says = if informed && acting.term >= node.term {
                        if says != NodeFault::NotHeard {
                            node.term = acting.term;
                        }
                        says
                    } else {
                        NodeFault::NotHeard
                    };
                    fault.insert(NodeId::new(format!("n{index}")), says);
                }
                let seen = Seen {
                    now_unix_ms: now + members[acting.member].clock_ahead_ms,
                    leading_for_ms: now - acting.since,
                    ages,
                    rollouts: if informed {
                        let ready = now >= START + ready_after;
                        let rollout = if ready {
                            Rollout::Ready
                        } else {
                            Rollout::Running
                        };
                        BTreeMap::from([(web(), rollout)])
                    } else {
                        BTreeMap::new()
                    },
                    rollout_disturbed: informed.then(|| disturbed.clone()),
                    ready: informed.then_some(true),
                    fault,
                    // The one that has lost doesn't know that yet.
                    fault_refused: refused.clone().filter(|_| !stale),
                };
                let obeys = |node: &Node| now >= node.silent_until && acting.term >= node.term;
                match next_step(&record, ALLOWED, &seen) {
                    Step::Wait => {}
                    Step::Advance { to, windows } => {
                        // The council takes no entry from a deposed leader.
                        if !dies && !stale {
                            checks.advance(id, record.phase, to, windows).unwrap();
                            if to == Phase::Calm {
                                calm_since = Some(now);
                            }
                        }
                    }
                    Step::OrderFault => {
                        for (index, node) in nodes.iter_mut().enumerate() {
                            if obeys(node) && order_lost != Some(index) && node.started.is_none() {
                                let finished = checks.checks[&id].phase == Phase::Finished;
                                prop_assert!(!finished, "broken after the verdict");
                                node.started = Some(now);
                                node.starts += 1;
                            }
                        }
                    }
                    Step::ClearFault => {
                        for (index, node) in nodes.iter_mut().enumerate() {
                            if obeys(node)
                                && order_lost != Some(index)
                                && node.started.is_some()
                                && node.ended.is_none()
                            {
                                node.ended = Some(now);
                            }
                        }
                    }
                    Step::Read(ending) => {
                        // Nobody takes a deposed leader's answer, so
                        // where it looks doesn't matter.
                        let lie = windows_ago(&record, &seen);
                        if let (Some(before), false) = (lie.before, stale) {
                            prop_assert!(now - before.until_ms <= START + 1_000);
                        }
                        if let (Some(calm), false) = (lie.calm, stale) {
                            prop_assert_eq!(calm.from_ms - calm.until_ms, WINDOW);
                            prop_assert!(now - calm.from_ms >= calm_since.unwrap());
                            for node in &nodes {
                                let calm_until = now - calm.until_ms;
                                prop_assert!(node.started.is_none_or(|at| at >= calm_until));
                            }
                        }
                        let heard = nodes.iter().all(|node| now >= node.silent_until);
                        let calm = if heard { healthy() } else { silent() };
                        let evidence = Evidence {
                            fault: lie.fault.map(|_| FaultWindow {
                                window: calm.clone(),
                                took_effect: true,
                            }),
                            ..evidence(healthy(), calm)
                        };
                        let found = UndoChecks::default();
                        match after_reading(&record, &ending, &evidence, &found, &seen) {
                            _ if dies || stale => {}
                            AfterReading::ReadAgain => {}
                            AfterReading::StartFault => checks
                                .advance(id, Phase::Calm, Phase::FaultStarting, record.windows)
                                .unwrap(),
                            AfterReading::Finish { findings, undo } => {
                                prop_assert!(
                                    !matches!(findings.judgement.verdict, Verdict::Failed(_)),
                                    "{:?}",
                                    findings.judgement
                                );
                                if findings.judgement.verdict == Verdict::Held {
                                    let window = lie.fault.unwrap();
                                    prop_assert_eq!(window.from_ms - window.until_ms, FAULT);
                                    for node in &nodes {
                                        let (from, until) =
                                            (now - window.from_ms, now - window.until_ms);
                                        prop_assert!(node.started.unwrap() <= from);
                                        prop_assert!(node.ended.unwrap() >= until);
                                    }
                                }
                                let current = |_: &AppId| revision_now.clone();
                                checks
                                    .finish(id, record.phase, *findings, undo, now, current)
                                    .unwrap();
                            }
                        }
                    }
                }
            }
            if dies {
                leader = next_leader(&leader, &mut members, &checks, now);
            }
        }
        for node in &mut nodes {
            node.says(now);
            prop_assert!(node.starts <= 1);
            prop_assert!(
                node.started.is_none() || node.ended.is_some(),
                "still broken"
            );
        }
        Ok(())
    }

    /// Random courses hardly ever got here, so here it is by hand. Member 2
    /// restarts while nobody has led for an hour and a half, so it takes the
    /// phase for a young one and orders the fault. Member 0 knows that the
    /// phase is over two hours old. It ended the check at once, and the fault
    /// ran on.
    #[test]
    fn a_fault_ordered_by_a_restarted_leader_is_cleared_by_the_next_one() {
        // The calm window ends, and the fault would be ordered next.
        let calm = [Trouble::Nothing; CALM_TICKS];
        let then = [
            Trouble::NoLeader(89),
            Trouble::MemberRestarts(2),
            Trouble::NoLeader(40),
            Trouble::Nothing,
            Trouble::Nothing,
            Trouble::Election,
        ];
        run_course(&[&calm[..], &then].concat(), 0, [0; 3]).unwrap();
    }

    /// The old leader knows of the fault that's due, and not of the verdict. A
    /// node that obeyed it would start the fault with nobody left to clear it.
    #[test]
    fn a_leader_that_lost_cant_start_the_fault_after_the_verdict() {
        let calm = [Trouble::Nothing; CALM_TICKS];
        let then = [
            // Nobody orders the fault while a node is silent.
            Trouble::Silent(0, 20),
            Trouble::TwoLeaders(59),
            Trouble::FaultRefused,
        ];
        run_course(&[&calm[..], &then].concat(), 0, [0; 3]).unwrap();
    }

    proptest! {
        // Enough for every timing mistake we planted; the rarest took 741.
        #![proptest_config(ProptestConfig::with_cases(2_048))]

        /// Whatever happens to the leaders and the nodes: the check ends, the
        /// fault starts at most once on each node and is gone before the
        /// verdict, a good change is never called bad, and every window is
        /// read where it truly was.
        #[test]
        fn a_check_always_ends_cleanly(
            (troubles, ready_after) in course(),
            clocks_ahead in prop::array::uniform3(0_u64..600_000),
        ) {
            run_course(&troubles, ready_after, clocks_ahead)?;
        }
    }
}
