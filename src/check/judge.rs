//! The judge: from counts and events to a verdict.
//!
//! [`judge`] goes through the rules in a fixed order and stops at the first
//! that applies. The order matters: a window that something else disturbed
//! proves nothing, whatever its numbers say, and a broken bound comes before
//! a changed request rate, because a broken app drives its traffic away.

use serde::{Deserialize, Serialize};

use super::bounded::{Capped, ShortText};
use crate::meat::{AppId, NodeId};
use crate::wrapper::app_metrics::LATENCY_BUCKETS_MS;

/// Fewest requests in a window that can settle any error rate.
pub const MIN_REQUESTS_FOR_ERROR_RATE: u64 = 100;

/// Fewest requests that can settle an error rate of at most `bound`.
///
/// 100 requests without an error say nothing about 1 in 10,000. With three
/// times as many requests as it takes to expect one error, a window without
/// any is unlikely (5%) for an app that's over the bound. `0%` means "not one
/// error", which no number of requests proves, so it asks for what `1%` does.
pub fn requests_to_settle(bound: PartsPerMillion) -> u64 {
    let ppm = if bound.0 == 0 { 10_000 } else { bound.0 };
    3_000_000_u64
        .div_ceil(u64::from(ppm))
        .max(MIN_REQUESTS_FOR_ERROR_RATE)
}

/// Fewest timed requests in a window that can settle a p99: with 300, three
/// slow ones are allowed and a fourth breaks the bound.
pub const MIN_REQUESTS_FOR_P99: u64 = 300;

/// An error rate in parts per million, so comparisons stay in integers.
/// `1%` is 10,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PartsPerMillion(pub u32);

/// What has to hold. Every bound is "at most".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bounds {
    /// 5xx answers as a share of all answers.
    pub error_rate: Option<PartsPerMillion>,
    /// 99 of 100 requests got their response head within this many
    /// milliseconds. Always one of [`LATENCY_BUCKETS_MS`]: the parser
    /// refuses any other value.
    pub p99_ms: Option<u64>,
    /// Restarts of the app's instances, all together.
    pub restarts: Option<u64>,
}

impl Bounds {
    /// Whether any bound needs the ingress's counts.
    fn needs_requests(&self) -> bool {
        self.error_rate.is_some() || self.p99_ms.is_some()
    }
}

/// The ingress's counts for one window, added up over every ingress node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestCounts {
    /// Requests that got an answer.
    pub answered: u64,
    /// The 5xx answers among them.
    pub errors: u64,
    /// Requests whose client left before the app answered.
    pub abandoned: u64,
    /// Requests the ingress redirected or rate-limited. Not in `answered`.
    pub intercepted: u64,
    /// Timed answers per bucket, not cumulative; the last is over the
    /// highest bound.
    pub latency: [u64; LATENCY_BUCKETS_MS.len() + 1],
}

impl RequestCounts {
    /// Requests the app was asked to answer.
    fn asked(&self) -> u64 {
        self.answered.saturating_add(self.abandoned)
    }

    fn timed(&self) -> u64 {
        self.latency.iter().sum()
    }

    /// Timed answers that took longer than `bound_ms`.
    fn slower_than(&self, bound_ms: u64) -> u64 {
        let first_over = LATENCY_BUCKETS_MS.partition_point(|bound| *bound <= bound_ms);
        self.latency[first_over..].iter().sum()
    }

    /// The bucket 99 of 100 timed answers fall in, or `None` with none.
    fn p99_bucket(&self) -> Option<usize> {
        let timed = self.timed();
        if timed == 0 {
            return None;
        }
        let mut within = 0;
        self.latency.iter().position(|count| {
            within += count;
            over_one_percent(timed - within, timed) == Some(false)
        })
    }

    /// The p99, as precisely as the buckets tell it.
    pub fn p99(&self) -> Option<Latency> {
        self.p99_bucket().map(|bucket| {
            LATENCY_BUCKETS_MS
                .get(bucket)
                .map_or(Latency::OverHighest, |bound| Latency::AtMostMs(*bound))
        })
    }
}

/// Whether `part` is more than 1% of `whole`; `None` when `whole` is zero.
fn over_one_percent(part: u64, whole: u64) -> Option<bool> {
    (whole > 0).then(|| u128::from(part) * 100 > u128::from(whole))
}

/// A latency read from a histogram: a bound, never an exact time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Latency {
    /// At most this many milliseconds.
    AtMostMs(u64),
    /// Over the highest bucket bound.
    OverHighest,
}

/// Something other than the checked change that touched the app, or the
/// fault's target, during the checked time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Disturbance {
    /// Its spec was changed again.
    SpecChanged { app: AppId },
    /// Its replica count moved, by a person or the autoscaler.
    ReplicasChanged { app: AppId },
    /// It was stopped.
    Stopped { app: AppId },
    /// It was deleted.
    Deleted { app: AppId },
    /// A replica moved, or a node it runs on was drained.
    Moved { app: AppId },
    /// A fault that isn't the check's own.
    OtherFault { app: AppId, fault: ShortText },
}

/// What was measured in one window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Window {
    /// How long it lasted.
    pub seconds: u64,
    /// `None` when an ingress node couldn't give its counts for the whole
    /// window.
    pub requests: Option<RequestCounts>,
    /// `None` when a node that ran the app couldn't say.
    pub restarts: Option<u64>,
    /// The nodes whose counts are missing, when `requests` or `restarts` is
    /// `None`.
    pub counts_missing_from: Vec<NodeId>,
    /// The nodes whose event log doesn't cover the whole window. Unless it's
    /// empty, an empty `disturbances` means nothing.
    pub events_missing_from: Vec<NodeId>,
    /// Everything else that happened in it.
    pub disturbances: Vec<Disturbance>,
    /// Whether every replica was ready at the end: of the window, or of the
    /// time a restart is allowed once a fault has been cleared.
    pub ready_at_end: bool,
}

/// The fault window, and whether its fault did anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultWindow {
    /// What was measured while the fault ran.
    pub window: Window,
    /// Whether the cluster saw evidence that the fault took effect.
    pub took_effect: bool,
}

/// Everything the judge looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    /// The window before the change; `None` for a new app.
    pub before: Option<Window>,
    /// The window after the rollout.
    pub calm: Window,
    /// The window with the fault, if the check has one and the calm window
    /// held.
    pub fault: Option<FaultWindow>,
}

/// Which window settled the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Stage {
    /// No window began: the rollout failed.
    Rollout,
    /// The window after the rollout.
    Calm,
    /// The window with the fault.
    Fault,
}

/// A measure a bound is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Measure {
    /// 5xx answers as a share of all answers.
    ErrorRate,
    /// Time to the response head, for 99 of 100 requests.
    P99,
    /// Restarted instances.
    Restarts,
}

/// Why a check failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Failure {
    /// The measure went over its bound.
    Broken(Measure),
    /// Not every replica was ready at the end of the window.
    NotReady,
    /// The rollout of this app failed, so no window began. The leader says
    /// this one and the next; the judge only sees a finished rollout.
    RolloutFailed { app: AppId },
    /// This app wasn't ready on the new spec in the time a rollout gets.
    RolloutTimedOut { app: AppId },
}

/// Why a check proved nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Doubt {
    /// Something else happened in the window.
    Disturbed(Capped<Disturbance>),
    /// These nodes' event logs don't cover the window, so something may have.
    EventsMissing(Capped<NodeId>),
    /// These nodes couldn't give their counts for the whole window.
    CountsMissing(Capped<NodeId>),
    /// More of the nodes the check needs were unreachable before it began
    /// than it can name and leave out. The leader says this one.
    TooManyUnreachable { nodes: u64 },
    /// The fault left no evidence that it took effect.
    FaultHadNoEffect,
    /// A bound needs more requests than the window had.
    TooFewRequests {
        measure: Measure,
        seen: u64,
        needed: u64,
    },
    /// The bound holds if the abandoned requests would have gone well, and
    /// breaks if they wouldn't.
    AbandonedDecide { measure: Measure, abandoned: u64 },
    /// The request rate is under half or over twice the rate before.
    RateChanged,
    /// The fault was refused when its turn came. The leader says this one
    /// and the next two; the judge only sees windows that ran.
    FaultRefused { reason: ShortText },
    /// The fault was gone before its time was up.
    FaultEndedEarly,
    /// Nobody led the council for so long after the last window that the
    /// counts can't be relied on.
    JudgedTooLate,
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Verdict {
    /// Every bound held in every window.
    Held,
    /// The change broke a bound, or the app.
    Failed(Vec<Failure>),
    /// Nothing was proved.
    Inconclusive(Doubt),
}

/// The verdict, and the window that settled it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judgement {
    /// The answer.
    pub verdict: Verdict,
    /// The window that settled it.
    pub stage: Stage,
    /// Whether the app was fully ready at the end of that window. An
    /// `inconclusive` has to say so when it wasn't: "nothing was proved"
    /// alone would hide that the app is down.
    pub ready: bool,
    /// Whether the request rate could be compared with the one before.
    /// `false` for a new app, and when the window before was disturbed,
    /// unknown, or had too few requests to compare with.
    pub rate_compared: bool,
}

/// How one bound fared in one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Held,
    Broken,
    TooFew { seen: u64, needed: u64 },
    AbandonedDecide,
}

/// Judge a finished check.
pub fn judge(bounds: &Bounds, evidence: &Evidence) -> Judgement {
    let before = evidence.before.as_ref().filter(|before| has_a_rate(before));
    let verdict = judge_window(bounds, &evidence.calm, before, true);
    let rate_compared = before.is_some() && evidence.calm.requests.is_some();
    let Some(fault) = evidence.fault.as_ref().filter(|_| verdict == Verdict::Held) else {
        return Judgement {
            verdict,
            stage: Stage::Calm,
            ready: evidence.calm.ready_at_end,
            rate_compared,
        };
    };
    Judgement {
        verdict: judge_window(bounds, &fault.window, None, fault.took_effect),
        stage: Stage::Fault,
        ready: fault.window.ready_at_end,
        rate_compared,
    }
}

/// Judge one window. `before` is what its request rate is compared with.
fn judge_window(
    bounds: &Bounds,
    window: &Window,
    before: Option<&Window>,
    took_effect: bool,
) -> Verdict {
    if !window.disturbances.is_empty() {
        return Verdict::Inconclusive(Doubt::Disturbed(Capped::of(&window.disturbances)));
    }
    if !window.events_missing_from.is_empty() {
        return Verdict::Inconclusive(Doubt::EventsMissing(Capped::of(
            &window.events_missing_from,
        )));
    }
    let Some(outcomes) = outcomes(bounds, window) else {
        return Verdict::Inconclusive(Doubt::CountsMissing(Capped::of(
            &window.counts_missing_from,
        )));
    };
    if !took_effect {
        return Verdict::Inconclusive(Doubt::FaultHadNoEffect);
    }

    let mut failures: Vec<Failure> = outcomes
        .iter()
        .filter(|(_, outcome)| *outcome == Outcome::Broken)
        .map(|(measure, _)| Failure::Broken(*measure))
        .collect();
    let rate = if bounds.needs_requests() {
        compare_rates(before, window)
    } else {
        Rate::Similar
    };
    // More than twice the load may be what broke the bound. Less load is no
    // excuse: a broken app drives its traffic away.
    if rate == Rate::MoreThanDoubled && window.ready_at_end && !failures.is_empty() {
        return Verdict::Inconclusive(Doubt::RateChanged);
    }
    if !window.ready_at_end {
        failures.push(Failure::NotReady);
    }
    if !failures.is_empty() {
        return Verdict::Failed(failures);
    }

    for (measure, outcome) in outcomes {
        match outcome {
            Outcome::TooFew { seen, needed } => {
                return Verdict::Inconclusive(Doubt::TooFewRequests {
                    measure,
                    seen,
                    needed,
                });
            }
            Outcome::AbandonedDecide => {
                let abandoned = window.requests.map_or(0, |counts| counts.abandoned);
                return Verdict::Inconclusive(Doubt::AbandonedDecide { measure, abandoned });
            }
            Outcome::Held | Outcome::Broken => {}
        }
    }
    if rate != Rate::Similar {
        return Verdict::Inconclusive(Doubt::RateChanged);
    }
    Verdict::Held
}

/// Every bound's outcome, or `None` when a count a bound needs is missing.
fn outcomes(bounds: &Bounds, window: &Window) -> Option<Vec<(Measure, Outcome)>> {
    let mut outcomes = Vec::new();
    if let Some(bound) = bounds.error_rate {
        let outcome = error_rate_outcome(bound, &window.requests?);
        outcomes.push((Measure::ErrorRate, outcome));
    }
    if let Some(bound) = bounds.p99_ms {
        outcomes.push((Measure::P99, p99_outcome(bound, &window.requests?)));
    }
    if let Some(bound) = bounds.restarts {
        let outcome = if window.restarts? > bound {
            Outcome::Broken
        } else {
            Outcome::Held
        };
        outcomes.push((Measure::Restarts, outcome));
    }
    Some(outcomes)
}

fn error_rate_outcome(bound: PartsPerMillion, counts: &RequestCounts) -> Outcome {
    let over = |errors: u64, asked: u64| {
        u128::from(errors) * 1_000_000 > u128::from(bound.0) * u128::from(asked)
    };
    settle(
        counts.asked(),
        requests_to_settle(bound),
        counts.errors,
        counts.abandoned,
        over,
    )
}

fn p99_outcome(bound_ms: u64, counts: &RequestCounts) -> Outcome {
    settle(
        counts.timed().saturating_add(counts.abandoned),
        MIN_REQUESTS_FOR_P99,
        counts.slower_than(bound_ms),
        counts.abandoned,
        |slow, asked| over_one_percent(slow, asked) == Some(true),
    )
}

/// How a bound fared when `bad` of `asked` requests went badly. `over` says
/// whether that many bad ones of that many break it.
fn settle(
    asked: u64,
    needed: u64,
    bad: u64,
    abandoned: u64,
    over: impl Fn(u64, u64) -> bool,
) -> Outcome {
    // Broken even if every request missing up to the minimum, and every
    // abandoned one, had gone well: no more traffic could have saved it.
    if over(bad, asked.max(needed)) {
        return Outcome::Broken;
    }
    if asked < needed {
        return Outcome::TooFew {
            seen: asked,
            needed,
        };
    }
    // And again as if every abandoned one had gone badly.
    if over(bad.saturating_add(abandoned), asked) {
        return Outcome::AbandonedDecide;
    }
    Outcome::Held
}

/// Whether nothing else touched the app in `window`, as far as every node
/// knows.
fn undisturbed(window: &Window) -> bool {
    window.disturbances.is_empty() && window.events_missing_from.is_empty()
}

/// Whether a request rate can be compared with `before`'s. Against a handful
/// of requests any traffic has "more than doubled", and that would excuse a
/// broken bound.
fn has_a_rate(before: &Window) -> bool {
    undisturbed(before)
        && before
            .requests
            .is_some_and(|counts| counts.asked() >= MIN_REQUESTS_FOR_ERROR_RATE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rate {
    Similar,
    LessThanHalf,
    MoreThanDoubled,
}

/// How `window`'s request rate compares with the one before. With nothing
/// to compare it with, it counts as similar: the bounds are absolute.
fn compare_rates(before: Option<&Window>, window: &Window) -> Rate {
    let Some(before) = before else {
        return Rate::Similar;
    };
    let (Some(then), Some(now)) = (before.requests, window.requests) else {
        return Rate::Similar;
    };
    // now / seconds against then / seconds, without dividing.
    let now = u128::from(now.asked()) * u128::from(before.seconds);
    let then = u128::from(then.asked()) * u128::from(window.seconds);
    if now > then * 2 {
        Rate::MoreThanDoubled
    } else if now * 2 < then {
        Rate::LessThanHalf
    } else {
        Rate::Similar
    }
}

/// How the version before the change compares with one that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldVersion {
    /// It did better in some way the new one failed.
    Better,
    /// It was at least as bad in every way the new one failed. Putting it
    /// back would swap one broken version for another.
    AsBad,
    /// There's nothing to go by: a new app, a window before that something
    /// else touched or that had too few requests, or a leader that can't tell
    /// where that window was.
    NotKnown,
}

/// Compare the old version with the new one, in the ways the new one failed.
pub fn compare_old_version(evidence: &Evidence, judgement: &Judgement) -> OldVersion {
    let Verdict::Failed(failures) = &judgement.verdict else {
        return OldVersion::NotKnown;
    };
    let Some(before) = evidence
        .before
        .as_ref()
        .filter(|before| undisturbed(before))
    else {
        return OldVersion::NotKnown;
    };
    let after = match (&evidence.fault, judgement.stage) {
        (Some(fault), Stage::Fault) => &fault.window,
        _ => &evidence.calm,
    };
    let as_bad: Vec<Option<bool>> = failures
        .iter()
        .map(|failure| as_bad(failure, before, after))
        .collect();
    if as_bad.contains(&Some(false)) {
        OldVersion::Better
    } else if as_bad.is_empty() || as_bad.contains(&None) {
        OldVersion::NotKnown
    } else {
        OldVersion::AsBad
    }
}

/// Whether `before` was at least as bad as `after` at `failure`, or `None`
/// when that isn't known.
fn as_bad(failure: &Failure, before: &Window, after: &Window) -> Option<bool> {
    Some(match failure {
        // A rollout that never got there left the app not ready.
        Failure::NotReady | Failure::RolloutFailed { .. } | Failure::RolloutTimedOut { .. } => {
            !before.ready_at_end
        }
        Failure::Broken(Measure::Restarts) => {
            // Per second, as the windows can differ in length.
            u128::from(before.restarts?) * u128::from(after.seconds)
                >= u128::from(after.restarts?) * u128::from(before.seconds)
        }
        Failure::Broken(Measure::ErrorRate) => {
            let (then, now) = (before.requests?, after.requests?);
            if then.asked() < MIN_REQUESTS_FOR_ERROR_RATE {
                return None;
            }
            u128::from(then.errors) * u128::from(now.asked())
                >= u128::from(now.errors) * u128::from(then.asked())
        }
        Failure::Broken(Measure::P99) => {
            let then = before.requests?;
            if then.timed() < MIN_REQUESTS_FOR_P99 {
                return None;
            }
            then.p99_bucket()? >= after.requests?.p99_bucket()?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const FAST: usize = 5; // at most 100 ms
    const SLOW: usize = 14; // at most 2 s

    fn all_bounds() -> Bounds {
        Bounds {
            error_rate: Some(PartsPerMillion(10_000)),
            p99_ms: Some(300),
            restarts: Some(0),
        }
    }

    /// `answered` requests, `errors` of them 5xx and `slow` of them slow.
    fn counts(answered: u64, errors: u64, slow: u64) -> RequestCounts {
        let mut latency = [0; LATENCY_BUCKETS_MS.len() + 1];
        latency[FAST] = answered - slow;
        latency[SLOW] = slow;
        RequestCounts {
            answered,
            errors,
            latency,
            ..RequestCounts::default()
        }
    }

    fn window(requests: RequestCounts) -> Window {
        Window {
            seconds: 300,
            requests: Some(requests),
            restarts: Some(0),
            counts_missing_from: Vec::new(),
            events_missing_from: Vec::new(),
            disturbances: Vec::new(),
            ready_at_end: true,
        }
    }

    fn evidence(calm: Window) -> Evidence {
        Evidence {
            before: Some(window(counts(1_000, 0, 0))),
            calm,
            fault: None,
        }
    }

    fn verdict(calm: Window) -> Verdict {
        judge(&all_bounds(), &evidence(calm)).verdict
    }

    fn other_fault() -> Disturbance {
        Disturbance::OtherFault {
            app: AppId::new("web", "shop"),
            fault: ShortText::new("kill"),
        }
    }

    #[test]
    fn a_change_inside_every_bound_holds() {
        assert_eq!(verdict(window(counts(1_000, 10, 10))), Verdict::Held);
    }

    #[test]
    fn each_broken_bound_fails_and_is_named() {
        let mut calm = window(counts(1_000, 11, 11));
        calm.restarts = Some(1);
        assert_eq!(
            verdict(calm),
            Verdict::Failed(vec![
                Failure::Broken(Measure::ErrorRate),
                Failure::Broken(Measure::P99),
                Failure::Broken(Measure::Restarts),
            ])
        );
    }

    #[test]
    fn an_app_that_is_not_ready_fails_with_every_bound_inside() {
        let mut calm = window(counts(1_000, 0, 0));
        calm.ready_at_end = false;
        assert_eq!(verdict(calm), Verdict::Failed(vec![Failure::NotReady]));
    }

    /// An app that used up its restarts before the window has none in it and
    /// gets no traffic. It mustn't hold.
    #[test]
    fn a_dead_app_with_no_traffic_and_no_restarts_fails() {
        let bounds = Bounds {
            restarts: Some(0),
            ..Bounds::default()
        };
        let mut calm = window(counts(0, 0, 0));
        calm.ready_at_end = false;
        let judgement = judge(&bounds, &evidence(calm));
        assert_eq!(judgement.verdict, Verdict::Failed(vec![Failure::NotReady]));
    }

    #[test]
    fn a_disturbance_beats_a_broken_bound() {
        let mut calm = window(counts(1_000, 500, 0));
        calm.disturbances = vec![other_fault()];
        assert_eq!(
            verdict(calm),
            Verdict::Inconclusive(Doubt::Disturbed(Capped::of(&[other_fault()])))
        );
    }

    #[test]
    fn a_disturbed_check_still_says_the_app_is_not_ready() {
        let mut calm = window(counts(1_000, 0, 0));
        calm.disturbances = vec![other_fault()];
        calm.ready_at_end = false;
        let judgement = judge(&all_bounds(), &evidence(calm));
        assert!(matches!(
            judgement.verdict,
            Verdict::Inconclusive(Doubt::Disturbed(_))
        ));
        assert!(!judgement.ready);
    }

    #[test]
    fn missing_counts_from_before_are_reported_and_the_bounds_still_decide() {
        let mut evidence = evidence(window(counts(5_000, 0, 0)));
        assert!(judge(&all_bounds(), &evidence).rate_compared);
        evidence.before = Some(Window {
            requests: None,
            ..window(counts(0, 0, 0))
        });
        let judgement = judge(&all_bounds(), &evidence);
        assert_eq!(judgement.verdict, Verdict::Held);
        assert!(!judgement.rate_compared);
    }

    #[test]
    fn missing_events_or_counts_are_inconclusive() {
        let mut no_events = window(counts(1_000, 0, 0));
        no_events.events_missing_from = vec![NodeId::new("n7")];
        let n7 = Capped::of(&[NodeId::new("n7")]);
        assert_eq!(
            verdict(no_events),
            Verdict::Inconclusive(Doubt::EventsMissing(n7.clone()))
        );
        let mut no_counts = window(counts(1_000, 0, 0));
        no_counts.requests = None;
        no_counts.counts_missing_from = vec![NodeId::new("n7")];
        assert_eq!(
            verdict(no_counts),
            Verdict::Inconclusive(Doubt::CountsMissing(n7.clone()))
        );
        let mut no_restarts = window(counts(1_000, 0, 0));
        no_restarts.restarts = None;
        no_restarts.counts_missing_from = vec![NodeId::new("n7")];
        assert_eq!(
            verdict(no_restarts),
            Verdict::Inconclusive(Doubt::CountsMissing(n7))
        );
    }

    #[test]
    fn a_restarts_check_needs_no_requests() {
        let bounds = Bounds {
            restarts: Some(0),
            ..Bounds::default()
        };
        let mut calm = window(counts(0, 0, 0));
        calm.requests = None;
        assert_eq!(judge(&bounds, &evidence(calm)).verdict, Verdict::Held);
    }

    #[test]
    fn a_bound_no_more_traffic_could_save_is_broken() {
        // An app that answers only 500s mustn't stay for lack of traffic.
        // Of 300 requests 3 may fail, so 4 failures of 4 settle it.
        for (answered, errors) in [(99, 99), (4, 4)] {
            assert_eq!(
                verdict(window(counts(answered, errors, 0))),
                Verdict::Failed(vec![Failure::Broken(Measure::ErrorRate)]),
                "{errors} of {answered}"
            );
        }
        // Of 300, 3 may be slow.
        assert_eq!(
            verdict(window(counts(150, 0, 4))),
            Verdict::Failed(vec![Failure::Broken(Measure::P99)])
        );
    }

    #[test]
    fn a_stricter_error_rate_needs_more_requests() {
        for (ppm, needed) in [
            (1_000_000, 100),
            (50_000, 100),
            (30_000, 100),
            (29_999, 101),
            (10_000, 300),
            (100, 30_000),
            (1, 3_000_000),
            (0, 300),
        ] {
            assert_eq!(
                requests_to_settle(PartsPerMillion(ppm)),
                needed,
                "{ppm} ppm"
            );
        }
    }

    #[test]
    fn too_few_requests_prove_nothing() {
        assert!(matches!(
            verdict(window(counts(150, 0, 3))),
            Verdict::Inconclusive(Doubt::TooFewRequests { .. })
        ));
        assert_eq!(
            verdict(window(counts(299, 3, 0))),
            Verdict::Inconclusive(Doubt::TooFewRequests {
                measure: Measure::ErrorRate,
                seen: 299,
                needed: 300,
            })
        );
        // 5% needs 100, so the p99's 300 is what's missing.
        let loose_rate = Bounds {
            error_rate: Some(PartsPerMillion(50_000)),
            ..all_bounds()
        };
        assert_eq!(
            judge(&loose_rate, &evidence(window(counts(299, 0, 0)))).verdict,
            Verdict::Inconclusive(Doubt::TooFewRequests {
                measure: Measure::P99,
                seen: 299,
                needed: 300,
            })
        );
    }

    #[test]
    fn abandoned_requests_that_could_go_either_way_are_inconclusive() {
        let mut requests = counts(1_000, 0, 0);
        requests.abandoned = 50;
        assert_eq!(
            verdict(window(requests)),
            Verdict::Inconclusive(Doubt::AbandonedDecide {
                measure: Measure::ErrorRate,
                abandoned: 50,
            })
        );
        // So few that the bound holds even if they'd all gone badly.
        requests.abandoned = 5;
        assert_eq!(verdict(window(requests)), Verdict::Held);
    }

    #[test]
    fn abandoned_requests_never_rescue_a_broken_bound() {
        let mut requests = counts(1_000, 200, 0);
        requests.abandoned = 50;
        assert_eq!(
            verdict(window(requests)),
            Verdict::Failed(vec![Failure::Broken(Measure::ErrorRate)])
        );
    }

    #[test]
    fn a_rate_that_changed_too_much_is_inconclusive() {
        for answered in [499, 2_001] {
            assert_eq!(
                verdict(window(counts(answered, 0, 0))),
                Verdict::Inconclusive(Doubt::RateChanged),
                "{answered} requests"
            );
        }
        for answered in [500, 2_000] {
            assert_eq!(
                verdict(window(counts(answered, 0, 0))),
                Verdict::Held,
                "{answered} requests"
            );
        }
    }

    #[test]
    fn fewer_requests_do_not_excuse_a_broken_bound_and_twice_as_many_do() {
        assert_eq!(
            verdict(window(counts(400, 200, 0))),
            Verdict::Failed(vec![Failure::Broken(Measure::ErrorRate)])
        );
        assert_eq!(
            verdict(window(counts(2_001, 200, 0))),
            Verdict::Inconclusive(Doubt::RateChanged)
        );
    }

    /// Against next to no traffic, anything has more than doubled.
    #[test]
    fn a_quiet_app_gets_no_excuse_from_its_rate() {
        let judged = |before: u64, calm: RequestCounts| {
            let evidence = Evidence {
                before: Some(window(counts(before, 0, 0))),
                ..evidence(window(calm))
            };
            judge(&all_bounds(), &evidence)
        };
        for before in [0, 99] {
            let broken = judged(before, counts(400, 400, 0));
            assert_eq!(
                broken.verdict,
                Verdict::Failed(vec![Failure::Broken(Measure::ErrorRate)])
            );
            assert!(!broken.rate_compared);
            assert_eq!(judged(before, counts(400, 0, 0)).verdict, Verdict::Held);
        }
        assert_eq!(
            judged(100, counts(400, 400, 0)).verdict,
            Verdict::Inconclusive(Doubt::RateChanged)
        );
    }

    #[test]
    fn a_rate_is_not_compared_with_a_disturbed_or_unknown_before() {
        let mut disturbed = window(counts(1_000, 0, 0));
        disturbed.disturbances = vec![other_fault()];
        let mut unknown = window(counts(1_000, 0, 0));
        unknown.events_missing_from = vec![NodeId::new("n7")];
        for before in [disturbed, unknown] {
            let evidence = Evidence {
                before: Some(before),
                ..evidence(window(counts(5_000, 0, 0)))
            };
            let judgement = judge(&all_bounds(), &evidence);
            assert_eq!(judgement.verdict, Verdict::Held);
            assert!(!judgement.rate_compared);
        }
    }

    #[test]
    fn rates_are_compared_per_second_not_per_window() {
        let mut calm = window(counts(600, 0, 0));
        calm.seconds = 150;
        // 600 in 150 s is 4 a second, against 3.3 a second before.
        assert_eq!(verdict(calm), Verdict::Held);
    }

    #[test]
    fn a_new_app_is_judged_without_a_before() {
        let evidence = Evidence {
            before: None,
            ..evidence(window(counts(5_000, 0, 0)))
        };
        assert_eq!(judge(&all_bounds(), &evidence).verdict, Verdict::Held);
    }

    #[test]
    fn a_change_that_breaks_only_under_the_fault_fails_in_that_stage() {
        let evidence = Evidence {
            fault: Some(FaultWindow {
                window: window(counts(1_000, 0, 500)),
                took_effect: true,
            }),
            ..evidence(window(counts(1_000, 0, 0)))
        };
        let judgement = judge(&all_bounds(), &evidence);
        assert_eq!(judgement.stage, Stage::Fault);
        assert_eq!(
            judgement.verdict,
            Verdict::Failed(vec![Failure::Broken(Measure::P99)])
        );
    }

    #[test]
    fn a_fault_that_did_nothing_proves_nothing() {
        let evidence = Evidence {
            fault: Some(FaultWindow {
                window: window(counts(1_000, 0, 0)),
                took_effect: false,
            }),
            ..evidence(window(counts(1_000, 0, 0)))
        };
        assert_eq!(
            judge(&all_bounds(), &evidence).verdict,
            Verdict::Inconclusive(Doubt::FaultHadNoEffect)
        );
    }

    #[test]
    fn the_p99_is_the_bucket_that_holds_99_of_100() {
        assert_eq!(counts(0, 0, 0).p99(), None);
        assert_eq!(counts(1_000, 0, 10).p99(), Some(Latency::AtMostMs(100)));
        assert_eq!(counts(1_000, 0, 11).p99(), Some(Latency::AtMostMs(2_000)));
        let mut off_the_scale = counts(0, 0, 0);
        off_the_scale.latency[LATENCY_BUCKETS_MS.len()] = 1;
        assert_eq!(off_the_scale.p99(), Some(Latency::OverHighest));
    }

    #[test]
    fn an_old_version_as_bad_as_the_new_one_is_not_worth_restoring() {
        let compared = |before: Window, calm: Window| {
            let evidence = Evidence {
                before: Some(before),
                calm,
                fault: None,
            };
            let judgement = judge(&all_bounds(), &evidence);
            assert!(matches!(judgement.verdict, Verdict::Failed(_)));
            compare_old_version(&evidence, &judgement)
        };
        let errors = |errors| window(counts(1_000, errors, 0));
        assert_eq!(compared(errors(300), errors(200)), OldVersion::AsBad);
        assert_eq!(compared(errors(200), errors(200)), OldVersion::AsBad);
        assert_eq!(compared(errors(100), errors(200)), OldVersion::Better);
        // As bad in one way and fine in the other is still better.
        assert_eq!(
            compared(errors(300), window(counts(1_000, 200, 500))),
            OldVersion::Better
        );
        let mut not_ready = errors(0);
        not_ready.ready_at_end = false;
        assert_eq!(
            compared(not_ready.clone(), not_ready.clone()),
            OldVersion::AsBad
        );
        assert_eq!(compared(errors(0), not_ready), OldVersion::Better);
    }

    /// "Not known" has to mean undo: 1 failure of 2 isn't a worse version
    /// than 50 of 1,000.
    #[test]
    fn a_before_that_proves_nothing_does_not_block_the_undo() {
        let compared = |before: Window, calm: RequestCounts| {
            let evidence = Evidence {
                before: Some(before),
                ..evidence(window(calm))
            };
            let judgement = judge(&all_bounds(), &evidence);
            assert!(matches!(judgement.verdict, Verdict::Failed(_)));
            compare_old_version(&evidence, &judgement)
        };
        let failing = counts(1_000, 50, 0);
        assert_eq!(
            compared(window(counts(2, 1, 0)), failing),
            OldVersion::NotKnown
        );
        assert_eq!(
            compared(window(counts(299, 0, 299)), counts(500, 0, 50)),
            OldVersion::NotKnown
        );
        assert_eq!(
            compared(window(counts(1_000, 500, 0)), failing),
            OldVersion::AsBad
        );
        let mut disturbed = window(counts(1_000, 500, 0));
        disturbed.disturbances = vec![other_fault()];
        assert_eq!(compared(disturbed, failing), OldVersion::NotKnown);
        let mut unknown = window(counts(1_000, 500, 0));
        unknown.events_missing_from = vec![NodeId::new("n7")];
        assert_eq!(compared(unknown, failing), OldVersion::NotKnown);
    }

    #[test]
    fn a_new_app_has_no_old_version_to_compare() {
        let evidence = Evidence {
            before: None,
            ..evidence(window(counts(1_000, 500, 0)))
        };
        let judgement = judge(&all_bounds(), &evidence);
        assert_eq!(
            compare_old_version(&evidence, &judgement),
            OldVersion::NotKnown
        );
    }

    proptest! {
        /// Whatever the numbers, a window something else touched never holds.
        #[test]
        fn a_disturbance_never_yields_held(
            answered in 0u64..5_000,
            errors in 0u64..5_000,
            slow in 0u64..5_000,
            abandoned in 0u64..5_000,
            restarts in 0u64..3,
            ready in any::<bool>(),
            in_fault_window in any::<bool>(),
        ) {
            let mut requests = counts(answered, errors.min(answered), slow.min(answered));
            requests.abandoned = abandoned;
            let mut touched = window(requests);
            touched.restarts = Some(restarts);
            touched.ready_at_end = ready;
            touched.disturbances = vec![other_fault()];
            let evidence = if in_fault_window {
                Evidence {
                    fault: Some(FaultWindow { window: touched, took_effect: true }),
                    ..evidence(window(counts(1_000, 0, 0)))
                }
            } else {
                evidence(touched)
            };
            prop_assert_ne!(judge(&all_bounds(), &evidence).verdict, Verdict::Held);
        }

        /// More errors, slow answers or abandoned requests never turn a
        /// check that didn't hold into one that did.
        #[test]
        fn worse_numbers_never_help(
            answered in 300u64..2_000,
            errors in 0u64..300,
            slow in 0u64..300,
            abandoned in 0u64..100,
        ) {
            let bounds = all_bounds();
            let new_app = |requests| Evidence {
                before: None,
                ..evidence(window(requests))
            };
            let mut requests = counts(answered, errors, slow);
            requests.abandoned = abandoned;
            let held = judge(&bounds, &new_app(requests)).verdict == Verdict::Held;
            let mut worse = [counts(answered, errors + 1, slow), counts(answered, errors, slow + 1), requests];
            worse[0].abandoned = abandoned;
            worse[1].abandoned = abandoned;
            worse[2].abandoned += 1;
            for requests in worse {
                let verdict = judge(&bounds, &new_app(requests)).verdict;
                prop_assert!(held || verdict != Verdict::Held);
            }
        }
    }
}
