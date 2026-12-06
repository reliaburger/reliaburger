//! Telling a runtime that is slow to answer from one that has lost a
//! workload (#2288, #2293).
//!
//! A runtime read can go unanswered (`StateUnavailable`: a process owner
//! past its 2 s request timeout, or busy with another operation) while the
//! workload it's about is fine. One such read says nothing; reads that go
//! unanswered in a row for a stretch of time say the workload is lost.

use std::time::Duration;

/// The fewest unanswered reads in a row that give up on a workload, so one
/// read that hangs past the patience can't do it alone.
const MIN_MISSES: u32 = 3;

/// A workload's runtime reads that went unanswered, in a row.
pub(crate) struct UnansweredReads {
    /// What the reads are, for the reason: "exit poll", "state read".
    what: &'static str,
    patience: Duration,
    since: Option<tokio::time::Instant>,
    misses: u32,
}

impl UnansweredReads {
    /// Count `what` reads that may go unanswered in a row for `patience`.
    pub(crate) fn new(what: &'static str, patience: Duration) -> Self {
        Self {
            what,
            patience,
            since: None,
            misses: 0,
        }
    }

    /// The runtime answered: the next miss starts a new run.
    pub(crate) fn answered(&mut self) {
        self.since = None;
        self.misses = 0;
    }

    /// Count a read the runtime didn't answer. `Err` with the reason to
    /// give up once the misses have lasted the patience, and there have
    /// been at least [`MIN_MISSES`] of them.
    pub(crate) fn missed(&mut self, error: &crate::grill::GrillError) -> Result<(), String> {
        let since = *self.since.get_or_insert_with(tokio::time::Instant::now);
        self.misses = self.misses.saturating_add(1);
        let waited = since.elapsed();
        if self.misses < MIN_MISSES || waited < self.patience {
            return Ok(());
        }
        Err(format!(
            "no {} answered for {:.1}s ({} in a row); last: {error}",
            self.what,
            waited.as_secs_f64(),
            self.misses
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busy() -> crate::grill::GrillError {
        crate::grill::GrillError::StateUnavailable {
            instance: crate::grill::InstanceId("default__web-0".into()),
            reason: "process owner is busy".into(),
        }
    }

    #[test]
    fn misses_within_the_patience_are_waited_out() {
        let mut reads = UnansweredReads::new("state read", Duration::from_secs(60));
        for _ in 0..10 {
            assert!(reads.missed(&busy()).is_ok());
        }
    }

    #[test]
    fn fewer_than_three_misses_never_give_up_however_long_they_took() {
        let mut reads = UnansweredReads::new("state read", Duration::ZERO);
        assert!(reads.missed(&busy()).is_ok());
        assert!(reads.missed(&busy()).is_ok());
        let reason = reads.missed(&busy()).unwrap_err();
        assert!(reason.starts_with("no state read answered for"), "{reason}");
        assert!(reason.contains("(3 in a row)"), "{reason}");
        assert!(reason.contains("process owner is busy"), "{reason}");
    }

    #[test]
    fn an_answer_starts_a_new_run_of_misses() {
        let mut reads = UnansweredReads::new("exit poll", Duration::ZERO);
        assert!(reads.missed(&busy()).is_ok());
        assert!(reads.missed(&busy()).is_ok());
        reads.answered();
        assert!(reads.missed(&busy()).is_ok());
        assert!(reads.missed(&busy()).is_ok());
    }
}
