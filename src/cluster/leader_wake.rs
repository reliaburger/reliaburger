//! What makes the leader's scheduling loop run before its next tick (#3374).
//!
//! The loop ticks every two seconds. A rolling deploy waited for that tick
//! three times: to grant the step, to route to the replacement, and to
//! finish the rollout. So the loop also runs when one of the two things it
//! plans from arrives: a report with news in it, or a committed app spec.
//!
//! The tick stays, and nothing here moves it. Whatever isn't listed above
//! waits for it, and so does a wake-up that's lost.
//!
//! A pass reads the whole cluster's state, so on a large one it isn't
//! cheap. [`LeaderWake`] therefore leaves [`GAP_PER_PASS`] times as long as
//! the last pass took before it starts another early one: early passes take
//! up at most a fifth of the loop's time, whatever the cluster's size. They
//! never delay a tick's pass by more than the one that's running.

use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::reporting::aggregator::AggregatedState;

/// How long the loop waits for more news before an early pass. One
/// `relish apply` may commit several apps, and a deploy's nodes may report
/// together: one pass should see them all.
const COALESCE: Duration = Duration::from_millis(50);

/// The gap after a pass before an early one may start, as a multiple of how
/// long that pass took.
const GAP_PER_PASS: u32 = 4;

/// How long after an election a new spec waits for the tick. When a cluster
/// forms, its first leader is elected before the other nodes have joined,
/// and an app placed at once would land on that one node whole. Afterwards
/// nothing moves it.
const SPECS_WAIT_AFTER_ELECTION: Duration = Duration::from_secs(10);

/// The shortest gap after a pass, however quick it was.
const MIN_GAP: Duration = Duration::from_millis(100);

/// Tells the leader's loop when to run an early pass.
pub(super) struct LeaderWake {
    reports: watch::Receiver<AggregatedState>,
    specs: watch::Receiver<u64>,
    /// The aggregator's news count when the last pass began.
    news_seen: u64,
    /// When the news not yet acted on is due, once there is some.
    due: Option<Instant>,
    /// No early pass before this.
    earliest: Instant,
    /// No early pass for a spec before this, and none at all while this node
    /// isn't known to lead.
    specs_from: Option<Instant>,
    pass_began: Option<Instant>,
}

impl LeaderWake {
    /// Watch `reports` for news and `specs`, the council's count of applied
    /// app specs, for a change.
    pub(super) fn new(
        reports: watch::Receiver<AggregatedState>,
        specs: watch::Receiver<u64>,
    ) -> Self {
        let news_seen = reports.borrow().news;
        Self {
            reports,
            specs,
            news_seen,
            due: None,
            earliest: Instant::now(),
            specs_from: None,
            pass_began: None,
        }
    }

    /// The loop has just noticed that this node leads. Until it has, a spec
    /// waits for the tick too: the pass it woke would be the one that
    /// notices, and would go on to place it. Reports still wake it at once.
    pub(super) fn elected(&mut self) {
        self.specs_from = Some(Instant::now() + SPECS_WAIT_AFTER_ELECTION);
    }

    /// This node no longer leads.
    pub(super) fn deposed(&mut self) {
        self.specs_from = None;
    }

    /// A pass begins, for whatever reason.
    pub(super) fn begin_pass(&mut self) {
        self.pass_began = Some(Instant::now());
    }

    /// The pass that has begun acts on all there is. Call it before the pass
    /// reads anything: what arrives from here on wakes the loop again. A pass
    /// that only answers a question doesn't call it, since it places nothing.
    pub(super) fn take_news(&mut self) {
        self.news_seen = self.reports.borrow_and_update().news;
        self.specs.mark_unchanged();
        self.due = None;
    }

    /// The pass has ended, however it ended.
    pub(super) fn end_pass(&mut self) {
        if let Some(began) = self.pass_began.take() {
            let now = Instant::now();
            let gap = (now.duration_since(began) * GAP_PER_PASS).max(MIN_GAP);
            self.earliest = now + gap;
        }
    }

    /// Wait until an early pass is due. Dropping the future loses nothing,
    /// so it can sit in a `select!`.
    pub(super) async fn woken(&mut self) {
        loop {
            let Some(due) = self.due else {
                tokio::select! {
                    () = changed(&mut self.reports) => {
                        if self.reports.borrow_and_update().news == self.news_seen {
                            continue;
                        }
                    }
                    () = changed(&mut self.specs) => {
                        // The tick's pass takes it.
                        if self.specs_from.is_none_or(|from| Instant::now() < from) {
                            continue;
                        }
                    }
                }
                self.due = Some(Instant::now() + COALESCE);
                continue;
            };
            tokio::time::sleep_until(due.max(self.earliest)).await;
            return;
        }
    }
}

/// Wait for `watched` to change, for ever once its sender is gone.
async fn changed<T>(watched: &mut watch::Receiver<T>) {
    if watched.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        reports: watch::Sender<AggregatedState>,
        specs: watch::Sender<u64>,
        wake: LeaderWake,
    }

    impl Rig {
        fn new() -> Self {
            let (reports, reports_rx) = watch::channel(AggregatedState::default());
            let (specs, specs_rx) = watch::channel(0);
            let mut wake = LeaderWake::new(reports_rx, specs_rx);
            // Most tests are about a leader of long standing.
            wake.specs_from = Some(Instant::now());
            Self {
                reports,
                specs,
                wake,
            }
        }

        fn news(&self) {
            self.reports.send_modify(|state| state.news += 1);
        }

        fn spec(&self) {
            self.specs.send_modify(|applied| *applied += 1);
        }

        /// How long until an early pass is due, or `None` if none is within
        /// ten seconds. Time is paused, so this is exact.
        async fn due_in(&mut self) -> Option<Duration> {
            let asked = Instant::now();
            tokio::time::timeout(Duration::from_secs(10), self.wake.woken())
                .await
                .ok()
                .map(|()| asked.elapsed())
        }

        /// One pass that takes `time`.
        async fn pass(&mut self, time: Duration) {
            self.wake.begin_pass();
            self.wake.take_news();
            tokio::time::advance(time).await;
            self.wake.end_pass();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn news_in_a_report_wakes_the_leader_once() {
        let mut rig = Rig::new();
        rig.news();
        assert_eq!(rig.due_in().await, Some(COALESCE));
        rig.pass(Duration::ZERO).await;
        assert_eq!(rig.due_in().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_spec_wakes_the_leader_once() {
        let mut rig = Rig::new();
        rig.spec();
        assert_eq!(rig.due_in().await, Some(COALESCE));
        rig.pass(Duration::ZERO).await;
        assert_eq!(rig.due_in().await, None);
    }

    /// The loop notices an election up to a tick late.
    #[tokio::test(start_paused = true)]
    async fn a_spec_wakes_nobody_unless_this_node_is_known_to_lead() {
        let mut rig = Rig::new();
        rig.wake.specs_from = None;
        rig.spec();
        assert_eq!(rig.due_in().await, None, "not elected yet");

        rig.wake.elected();
        tokio::time::advance(SPECS_WAIT_AFTER_ELECTION).await;
        rig.wake.deposed();
        rig.spec();
        assert_eq!(rig.due_in().await, None, "no longer the leader");
    }

    /// The first leader of a cluster that's forming may know only itself.
    #[tokio::test(start_paused = true)]
    async fn a_spec_right_after_an_election_waits_for_the_tick() {
        let mut rig = Rig::new();
        rig.wake.elected();
        rig.spec();
        assert_eq!(rig.due_in().await, None);
        // `due_in` gave up after ten seconds, so the wait is over.
        rig.spec();
        assert_eq!(rig.due_in().await, Some(COALESCE));
    }

    /// A failover plans from reports, and mustn't get slower.
    #[tokio::test(start_paused = true)]
    async fn a_report_right_after_an_election_wakes_the_leader() {
        let mut rig = Rig::new();
        rig.wake.elected();
        rig.news();
        assert_eq!(rig.due_in().await, Some(COALESCE));
    }

    /// A thousand nodes report 200 times a second with nothing new to say.
    #[tokio::test(start_paused = true)]
    async fn a_report_without_news_does_not_wake_the_leader() {
        let mut rig = Rig::new();
        rig.reports.send_modify(|_| {});
        assert_eq!(rig.due_in().await, None);
    }

    /// The pass may have read the state before the news came, so the news
    /// gets a pass of its own.
    #[tokio::test(start_paused = true)]
    async fn news_during_a_pass_gets_the_next_one() {
        let mut rig = Rig::new();
        rig.wake.begin_pass();
        rig.wake.take_news();
        rig.news();
        rig.wake.end_pass();
        assert_eq!(rig.due_in().await, Some(MIN_GAP));
    }

    /// The tick's pass covers what was waiting for an early one.
    #[tokio::test(start_paused = true)]
    async fn a_pass_takes_the_news_that_was_waiting() {
        let mut rig = Rig::new();
        rig.news();
        rig.spec();
        rig.pass(Duration::ZERO).await;
        assert_eq!(rig.due_in().await, None);
    }

    /// A forecast's pass ends before it places anything (#1682).
    #[tokio::test(start_paused = true)]
    async fn a_pass_that_answers_a_question_leaves_the_news_waiting() {
        let mut rig = Rig::new();
        rig.spec();
        rig.wake.begin_pass();
        rig.wake.end_pass();
        assert_eq!(rig.due_in().await, Some(MIN_GAP));
    }

    /// `select!` drops the future each time another arm wins.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_wait_keeps_its_news() {
        let mut rig = Rig::new();
        rig.news();
        let half = COALESCE / 2;
        assert!(tokio::time::timeout(half, rig.wake.woken()).await.is_err());
        assert_eq!(rig.due_in().await, Some(COALESCE - half));
    }

    #[tokio::test(start_paused = true)]
    async fn constant_news_takes_at_most_a_fifth_of_the_loops_time() {
        let mut rig = Rig::new();
        let pass = Duration::from_millis(300);
        rig.pass(pass).await;
        let began = Instant::now();
        let mut passes = 0;
        while began.elapsed() < Duration::from_secs(60) {
            rig.news();
            assert!(rig.due_in().await.is_some(), "news is never forgotten");
            rig.pass(pass).await;
            passes += 1;
        }
        assert!(passes > 0 && pass * passes <= Duration::from_secs(60) / 5 + pass);
    }

    /// The aggregator and the council stop before the loop does. A closed
    /// channel must leave the loop on its tick, not spin it.
    #[tokio::test(start_paused = true)]
    async fn a_closed_channel_wakes_nobody() {
        let mut rig = Rig::new();
        let (gone, gone_rx) = watch::channel(0);
        rig.wake.specs = gone_rx;
        drop(gone);
        assert_eq!(rig.due_in().await, None);
        rig.news();
        assert_eq!(rig.due_in().await, Some(COALESCE));
    }
}
