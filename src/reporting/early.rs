//! How often a node may report early (#3374).
//!
//! A node reports on a timer, and sends one report sooner when it has news
//! the leader acts on. [`EarlyBudget`] bounds those: an app that flaps
//! mustn't flood the leader, and a large cluster whose nodes all have news
//! at once mustn't either.

use std::time::Duration;

use tokio::time::Instant;

/// The early reports one node may save up in a small cluster: enough for
/// two deploys close together (each has two pieces of news, its
/// replacement turning healthy and its step finishing).
const MAX_BURST: u32 = 4;

/// The shortest time between two early reports once the saved ones are
/// spent.
const MIN_PERIOD: Duration = Duration::from_millis(500);

/// How much each node in the cluster adds to every node's period. At 5 ms
/// the nodes together send at most 200 early reports a second, which is
/// what the timers of 1,000 nodes send.
const PERIOD_PER_NODE: Duration = Duration::from_millis(5);

/// The early reports a whole cluster may send in one burst.
const CLUSTER_BURST: u32 = 1_000;

/// A token bucket for early reports, sized by the cluster.
///
/// It's kept as one instant rather than a count: when the bucket would be
/// full again. Each report moves that instant one period later, and a
/// report may go once the bucket is at most `burst - 1` periods from full.
/// The cluster's size may change between two calls.
#[derive(Debug, Default)]
pub(super) struct EarlyBudget {
    full_at: Option<Instant>,
}

impl EarlyBudget {
    /// The first moment from `now` on at which an early report may go, in a
    /// cluster of `nodes` whose timers fire every `report_interval`.
    pub(super) fn earliest(
        &self,
        now: Instant,
        nodes: usize,
        report_interval: Duration,
    ) -> Instant {
        let saved = period(nodes, report_interval) * (burst(nodes) - 1);
        self.full_at
            .and_then(|full_at| full_at.checked_sub(saved))
            .map_or(now, |earliest| earliest.max(now))
    }

    /// Record an early report sent at `now`.
    pub(super) fn spend(&mut self, now: Instant, nodes: usize, report_interval: Duration) {
        let from = self.full_at.map_or(now, |full_at| full_at.max(now));
        self.full_at = Some(from + period(nodes, report_interval));
    }
}

/// How long one early report takes to earn back, never longer than the
/// timer's own interval: past that the timer is there first anyway.
fn period(nodes: usize, report_interval: Duration) -> Duration {
    let nodes = u32::try_from(nodes).unwrap_or(u32::MAX);
    PERIOD_PER_NODE
        .saturating_mul(nodes)
        .min(report_interval)
        .max(MIN_PERIOD)
}

/// How many early reports a node may save up.
fn burst(nodes: usize) -> u32 {
    let nodes = u32::try_from(nodes).unwrap_or(u32::MAX).max(1);
    (CLUSTER_BURST / nodes).clamp(1, MAX_BURST)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(5);

    /// How many early reports a node that always has news sends in `time`.
    fn sent_in(time: Duration, nodes: usize) -> u32 {
        let start = Instant::now();
        let mut budget = EarlyBudget::default();
        let mut now = start;
        let mut sent = 0;
        loop {
            now = budget.earliest(now, nodes, INTERVAL);
            if now >= start + time {
                return sent;
            }
            budget.spend(now, nodes, INTERVAL);
            sent += 1;
        }
    }

    #[test]
    fn a_small_cluster_saves_four_reports_and_earns_two_a_second() {
        let now = Instant::now();
        let mut budget = EarlyBudget::default();
        for _ in 0..4 {
            assert_eq!(budget.earliest(now, 3, INTERVAL), now);
            budget.spend(now, 3, INTERVAL);
        }
        assert_eq!(
            budget.earliest(now, 3, INTERVAL),
            now + Duration::from_millis(500)
        );
        // A minute later all four are back, and no more than four.
        let later = now + Duration::from_secs(60);
        for _ in 0..4 {
            assert_eq!(budget.earliest(later, 3, INTERVAL), later);
            budget.spend(later, 3, INTERVAL);
        }
        assert!(budget.earliest(later, 3, INTERVAL) > later);
    }

    #[test]
    fn the_whole_cluster_earns_at_most_what_a_thousand_timers_send() {
        for nodes in [100, 250, 500, 1_000] {
            let minute = Duration::from_secs(60);
            // Past the saved burst, which is 1,000 reports at most.
            let sustained = sent_in(minute, nodes) - burst(nodes);
            assert!(
                sustained as usize * nodes <= 200 * 60,
                "{nodes} nodes send {} early reports a minute",
                sustained as usize * nodes
            );
            assert!(burst(nodes) as usize * nodes <= 1_000);
        }
    }

    /// Past 1,000 nodes the timers grow with the cluster, and early reports
    /// add at most as many again.
    #[test]
    fn a_node_never_sends_more_early_reports_than_timed_ones_at_scale() {
        let minute = Duration::from_secs(60);
        for nodes in [1_000, 5_000, usize::MAX] {
            assert_eq!(burst(nodes), 1);
            assert!(sent_in(minute, nodes) <= 12);
        }
    }

    #[test]
    fn a_report_interval_shorter_than_the_period_sets_it() {
        assert_eq!(
            period(1_000, Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        // Never under the floor, even with an interval of zero.
        assert_eq!(period(1_000, Duration::ZERO), MIN_PERIOD);
        assert_eq!(period(0, INTERVAL), MIN_PERIOD);
    }
}
