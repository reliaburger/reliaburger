//! How old a check's phase is, without asking a clock.
//!
//! Two machines' clocks may differ by a minute, and a check can outlive its
//! leader. A new leader whose clock is ahead would think a window was over
//! before it was. So every council member watches the checks go by, and notes
//! on its own stopwatch when it saw each phase begin. None of it is stored: a
//! member that restarts starts its stopwatch again.
//!
//! What it says is never more than the truth. A member may see an entry late,
//! or start in the middle of a phase, and then the window it waits for is a
//! later one. It's never a shorter one.

use std::collections::BTreeMap;

use super::record::{CheckId, CheckRecord, Checks, Phase};

/// How old the change and the current phase are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ages {
    change_ms: u64,
    change_exact: bool,
    /// At least how long ago the phase began.
    pub phase_ms: u64,
}

impl Ages {
    /// At least how long ago the change was written.
    pub fn change_ms(&self) -> u64 {
        self.change_ms
    }

    /// How long ago the change was written, if this member saw it happen.
    /// What came before the change can't be found from a guess.
    pub fn change_exactly_ms(&self) -> Option<u64> {
        self.change_exact.then_some(self.change_ms)
    }
}

/// When one check was seen to begin and to move on.
#[derive(Debug, Clone, Copy)]
struct Noted {
    change_at_ms: u64,
    change_exact: bool,
    phase: Phase,
    phase_at_ms: u64,
}

/// One council member's notes. Times are milliseconds on a clock that never
/// jumps, counted from wherever the caller likes.
#[derive(Debug, Default)]
pub struct Stopwatch {
    noted: BTreeMap<CheckId, Noted>,
}

impl Stopwatch {
    /// Note what's new in the council's state.
    ///
    /// `in_step` says that this member had everything the leader has, up to
    /// this moment. One that starts, or that catches up after losing touch,
    /// sees old entries as if they were new.
    pub fn observe(&mut self, checks: &Checks, in_step: bool, now_ms: u64) {
        self.noted.retain(|id, _| checks.checks.contains_key(id));
        for (id, check) in &checks.checks {
            if check.phase == Phase::Finished {
                self.noted.remove(id);
                continue;
            }
            let noted = self.noted.entry(*id).or_insert(Noted {
                change_at_ms: now_ms,
                change_exact: in_step && check.phase == Phase::RollingOut,
                phase: check.phase,
                phase_at_ms: now_ms,
            });
            if noted.phase != check.phase {
                noted.phase = check.phase;
                noted.phase_at_ms = now_ms;
            }
        }
    }

    /// How old `check`'s change and phase are; `None` when this member hasn't
    /// observed it in this phase yet, or when it's over.
    pub fn ages(&self, check: &CheckRecord, now_ms: u64) -> Option<Ages> {
        let noted = self
            .noted
            .get(&check.id)
            .filter(|noted| noted.phase == check.phase)?;
        Some(Ages {
            change_ms: now_ms.saturating_sub(noted.change_at_ms),
            change_exact: noted.change_exact,
            phase_ms: now_ms.saturating_sub(noted.phase_at_ms),
        })
    }
}

#[cfg(test)]
impl Ages {
    /// For a member that saw it all.
    pub fn known(change_ms: u64, phase_ms: u64) -> Self {
        Self {
            change_ms,
            change_exact: true,
            phase_ms,
        }
    }

    /// For one that came in the middle.
    pub fn at_least(change_ms: u64, phase_ms: u64) -> Self {
        Self {
            change_exact: false,
            ..Self::known(change_ms, phase_ms)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::record::tests::full;
    use super::*;

    const ID: CheckId = CheckId(7);

    fn council(phase: Phase) -> Checks {
        let check = CheckRecord {
            id: ID,
            phase,
            ..full()
        };
        Checks {
            checks: BTreeMap::from([(ID, check)]),
            last_id: 7,
        }
    }

    fn ages(stopwatch: &Stopwatch, phase: Phase, now_ms: u64) -> Option<Ages> {
        stopwatch.ages(&council(phase).checks[&ID], now_ms)
    }

    #[test]
    fn a_member_that_keeps_up_times_the_change_and_each_phase() {
        let mut stopwatch = Stopwatch::default();
        stopwatch.observe(&Checks::default(), true, 1_000);
        stopwatch.observe(&council(Phase::RollingOut), true, 5_000);
        stopwatch.observe(&council(Phase::RollingOut), true, 9_000);
        assert_eq!(
            ages(&stopwatch, Phase::RollingOut, 9_000),
            Some(Ages::known(4_000, 4_000))
        );
        // It can't say how old a phase is that it hasn't seen.
        assert_eq!(ages(&stopwatch, Phase::Calm, 20_000), None);
        stopwatch.observe(&council(Phase::Calm), true, 20_000);
        assert_eq!(
            ages(&stopwatch, Phase::Calm, 21_000),
            Some(Ages::known(16_000, 1_000))
        );
    }

    /// A restart or a catch-up makes old entries look new.
    #[test]
    fn a_member_that_missed_the_change_says_only_at_least() {
        for (phase, in_step) in [(Phase::RollingOut, false), (Phase::Calm, true)] {
            let mut stopwatch = Stopwatch::default();
            stopwatch.observe(&council(phase), in_step, 5_000);
            let ages = ages(&stopwatch, phase, 8_000).unwrap();
            assert_eq!(ages, Ages::at_least(3_000, 3_000), "{phase:?}");
            assert_eq!(ages.change_exactly_ms(), None);
        }
    }

    #[test]
    fn a_check_thats_over_or_forgotten_is_not_kept() {
        for after in [council(Phase::Finished), Checks::default()] {
            let mut stopwatch = Stopwatch::default();
            stopwatch.observe(&council(Phase::Calm), true, 1_000);
            stopwatch.observe(&after, true, 2_000);
            assert!(stopwatch.noted.is_empty());
        }
    }
}
