//! How long each turn of the node agent's loop takes.
//!
//! The agent loop (`BunAgent::run_loop`) runs one branch at a time, so a
//! caller waits for whatever turn is in progress. Every soak failure the loop
//! caused in 0.1.0 and 0.1.1 was a long turn. This meter makes turn length a
//! number: each finished turn lands in a histogram labelled by the branch
//! that ran it, and Bun exports the histogram through Mayo as
//! `bun_agent_loop_turn_seconds{branch}`.
//!
//! Tests also read the worst turn so far, including one still running, so a
//! starvation scenario can assert "no turn took a second" even when the turn
//! that broke the rule never finishes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::mayo::collector::CollectedMetric;
use crate::mayo::types::MetricKey;

use super::loop_watchdog::LoopHeartbeat;

/// The metric name the histogram is exported under.
pub const TURN_METRIC: &str = "bun_agent_loop_turn_seconds";

/// A turn at least this long is logged with its branch and what it handled.
pub const SLOW_TURN_LOG_THRESHOLD: Duration = Duration::from_millis(250);

/// The longest turn the starvation harness and the soak checker accept.
/// The report worker's deadline is 2 s, so a node breaks this well before it
/// goes stale.
pub const TURN_BUDGET: Duration = Duration::from_secs(1);

/// Upper bounds of the histogram buckets, in seconds. `+Inf` is implied.
const BUCKET_BOUNDS: [f64; 12] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Which branch of the loop's `select!` a turn ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopBranch {
    /// A report worker asked for a snapshot.
    Snapshot,
    /// A spawned stop finished its drain and signals.
    StopWait,
    /// A spawned workload identity signing finished.
    IdentitySigning,
    /// A spawned restart step (kill, create, start) finished.
    RestartStep,
    /// A spawned sweep of running instances' runtime states finished.
    StateSweep,
    /// Other work a turn spawned reported back: an upgrade's download, a
    /// firewall apply, an egress re-resolution.
    FollowUp,
    /// A deploy worker or health probe asked for an authoritative step.
    DeployOp,
    /// An `AgentCommand` from the API, `relish` or another subsystem.
    Command,
    /// The periodic health tick, whether due or forced by the starvation floor.
    HealthTick,
}

impl LoopBranch {
    const ALL: [LoopBranch; 9] = [
        LoopBranch::Snapshot,
        LoopBranch::StopWait,
        LoopBranch::IdentitySigning,
        LoopBranch::RestartStep,
        LoopBranch::StateSweep,
        LoopBranch::FollowUp,
        LoopBranch::DeployOp,
        LoopBranch::Command,
        LoopBranch::HealthTick,
    ];

    /// The `branch` label value.
    pub fn label(self) -> &'static str {
        match self {
            LoopBranch::Snapshot => "snapshot",
            LoopBranch::StopWait => "stop_wait",
            LoopBranch::IdentitySigning => "identity_signing",
            LoopBranch::RestartStep => "restart_step",
            LoopBranch::StateSweep => "state_sweep",
            LoopBranch::FollowUp => "follow_up",
            LoopBranch::DeployOp => "deploy_op",
            LoopBranch::Command => "command",
            LoopBranch::HealthTick => "health_tick",
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    /// The branch whose `as u8` is `index`, for the watchdog's heartbeat.
    pub(crate) fn from_index(index: u8) -> Option<LoopBranch> {
        Self::ALL.get(usize::from(index)).copied()
    }
}

/// A slow await inside a turn that the meter times, so a slow turn's log
/// line can say where its time went (#890). Parts may nest: the kernel
/// lock wait inside a view install counts towards both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPart {
    /// An fsync'd discovery journal write.
    JournalWrite,
    /// Waiting for a discovery journal write that an earlier turn left in
    /// flight off the loop. The write's own time was that earlier turn's
    /// journal write; this is the wait a later turn paid for it (#1100).
    InFlightWrite,
    /// An fsync'd egress owners checkpoint write, which programming a
    /// workload's egress before it starts waits for (#1266).
    EgressWrite,
    /// A read of the runtime's launch inventory.
    RuntimeInventory,
    /// Waiting for the eBPF handle's lock, which job tasks, faults and
    /// traces share with the loop.
    KernelLock,
    /// Installing a consumer view: kernel entries, routing table and DNS.
    ViewInstall,
    /// Reconciling the namespace-firewall maps, runtime cgroup reads included.
    FirewallSync,
}

impl TurnPart {
    /// Every part, in the order a slow turn's line lists them.
    const ALL: [TurnPart; 7] = [
        TurnPart::JournalWrite,
        TurnPart::InFlightWrite,
        TurnPart::EgressWrite,
        TurnPart::RuntimeInventory,
        TurnPart::KernelLock,
        TurnPart::ViewInstall,
        TurnPart::FirewallSync,
    ];

    /// How the slow-turn line names it.
    fn label(self) -> &'static str {
        match self {
            TurnPart::JournalWrite => "journal write",
            TurnPart::InFlightWrite => "wait for a write in flight",
            TurnPart::EgressWrite => "egress owners write",
            TurnPart::RuntimeInventory => "runtime inventory",
            TurnPart::KernelLock => "kernel lock wait",
            TurnPart::ViewInstall => "view install",
            TurnPart::FirewallSync => "firewall sync",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// What each part of the turn in progress has taken so far, and how often
/// the turn reached it.
struct PartTimes {
    nanos: [AtomicU64; TurnPart::ALL.len()],
    reached: [AtomicU64; TurnPart::ALL.len()],
}

impl PartTimes {
    const fn new() -> Self {
        Self {
            nanos: [const { AtomicU64::new(0) }; TurnPart::ALL.len()],
            reached: [const { AtomicU64::new(0) }; TurnPart::ALL.len()],
        }
    }

    fn clear(&self) {
        for part in TurnPart::ALL {
            self.nanos[part.index()].store(0, Ordering::Relaxed);
            self.reached[part.index()].store(0, Ordering::Relaxed);
        }
    }

    fn add(&self, part: TurnPart, took: Duration) {
        let nanos = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        self.nanos[part.index()].fetch_add(nanos, Ordering::Relaxed);
        self.reached[part.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Each part's total, or `None` for a part the turn never reached.
    fn snapshot(&self) -> [Option<Duration>; TurnPart::ALL.len()] {
        TurnPart::ALL.map(|part| {
            (self.reached[part.index()].load(Ordering::Relaxed) > 0)
                .then(|| Duration::from_nanos(self.nanos[part.index()].load(Ordering::Relaxed)))
        })
    }
}

/// One turn in progress: which branch, what it handled, when it began.
#[derive(Debug, Clone, Copy)]
pub struct Turn {
    branch: LoopBranch,
    /// The command or deploy-op variant, when the branch carries one.
    detail: Option<&'static str>,
    started: Instant,
}

impl Turn {
    fn describe(&self) -> String {
        match self.detail {
            Some(detail) => format!("{} ({detail})", self.branch.label()),
            None => self.branch.label().to_string(),
        }
    }
}

/// A finished (or still running) turn, as the harness sees it.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub struct TurnRecord {
    pub branch: LoopBranch,
    pub detail: Option<&'static str>,
    pub took: Duration,
    parts: [Option<Duration>; TurnPart::ALL.len()],
}

#[cfg(test)]
impl TurnRecord {
    /// What `part` took in this turn, or `None` if the turn never reached it.
    pub fn part(&self, part: TurnPart) -> Option<Duration> {
        self.parts[part.index()]
    }
}

#[cfg(test)]
impl std::fmt::Display for TurnRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} in {}", self.took, self.branch.label())?;
        if let Some(detail) = self.detail {
            write!(f, " ({detail})")?;
        }
        Ok(())
    }
}

/// Per-branch histogram: a count per bucket (not cumulative), the last one
/// for turns past every bound, plus the running sum Prometheus histograms
/// carry.
///
/// There is no separate turn count. A scrape runs on another thread while
/// turns finish, and reading a count apart from the buckets let one scrape
/// see a turn in `le="1"` but not in `+Inf` (#1419). The count is the sum of
/// the buckets one scrape read, so it can't disagree with them.
struct BranchHistogram {
    buckets: [AtomicU64; BUCKET_BOUNDS.len() + 1],
    sum_nanos: AtomicU64,
}

impl BranchHistogram {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BUCKET_BOUNDS.len() + 1],
            sum_nanos: AtomicU64::new(0),
        }
    }

    fn observe(&self, took: Duration) {
        let seconds = took.as_secs_f64();
        let bucket = BUCKET_BOUNDS
            .iter()
            .position(|bound| seconds <= *bound)
            .unwrap_or(BUCKET_BOUNDS.len());
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        let nanos = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        self.sum_nanos.fetch_add(nanos, Ordering::Relaxed);
    }

    /// Each bucket's count, read once, so every number a scrape exports
    /// comes from the same reading.
    fn counts(&self) -> [u64; BUCKET_BOUNDS.len() + 1] {
        std::array::from_fn(|bucket| self.buckets[bucket].load(Ordering::Relaxed))
    }
}

/// Times the agent loop's turns. The loop owns one through an `Arc`; the
/// metrics collector holds another and reads it every interval.
pub struct LoopTurnMeter {
    branches: [BranchHistogram; LoopBranch::ALL.len()],
    /// The timed parts of the turn in progress. The loop runs one turn at a
    /// time, so one set serves every turn, and `begin` clears it.
    parts: PartTimes,
    /// What the stall watchdog reads: the turn in progress (#1707).
    heartbeat: Arc<LoopHeartbeat>,
    /// Test-only: the longest finished turn and the turn in progress. A
    /// `std` mutex is fine here: it guards a copy and is never held across
    /// an `await`.
    #[cfg(test)]
    worst: std::sync::Mutex<Option<TurnRecord>>,
    #[cfg(test)]
    in_flight: std::sync::Mutex<Option<Turn>>,
    /// Test-only: the turn that finished last.
    #[cfg(test)]
    last: std::sync::Mutex<Option<TurnRecord>>,
}

impl Default for LoopTurnMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopTurnMeter {
    /// An empty meter.
    pub fn new() -> Self {
        Self {
            branches: [const { BranchHistogram::new() }; LoopBranch::ALL.len()],
            parts: PartTimes::new(),
            heartbeat: Arc::new(LoopHeartbeat::new()),
            #[cfg(test)]
            worst: std::sync::Mutex::new(None),
            #[cfg(test)]
            in_flight: std::sync::Mutex::new(None),
            #[cfg(test)]
            last: std::sync::Mutex::new(None),
        }
    }

    /// Start timing a turn of `branch`. `detail` names the command or deploy
    /// op it handles, for the slow-turn log.
    pub fn begin(&self, branch: LoopBranch, detail: Option<&'static str>) -> Turn {
        self.parts.clear();
        self.heartbeat.begin(branch, detail);
        let turn = Turn {
            branch,
            detail,
            started: Instant::now(),
        };
        #[cfg(test)]
        if let Ok(mut in_flight) = self.in_flight.lock() {
            *in_flight = Some(turn);
        }
        turn
    }

    /// The heartbeat the stall watchdog watches.
    pub fn heartbeat(&self) -> Arc<LoopHeartbeat> {
        Arc::clone(&self.heartbeat)
    }

    /// Add `took` to what `part` has cost the turn in progress.
    pub fn add_part(&self, part: TurnPart, took: Duration) {
        self.parts.add(part, took);
    }

    /// Record a finished turn, and log it when it ran long.
    pub fn finish(&self, turn: Turn) {
        self.heartbeat.finish();
        let took = turn.started.elapsed();
        self.branches[turn.branch.index()].observe(took);
        if took >= SLOW_TURN_LOG_THRESHOLD {
            crate::diag!("{}", self.slow_turn_line(&turn, took));
        }
        #[cfg(test)]
        {
            let record = TurnRecord {
                branch: turn.branch,
                detail: turn.detail,
                took,
                parts: self.parts.snapshot(),
            };
            if let Ok(mut in_flight) = self.in_flight.lock() {
                *in_flight = None;
            }
            if let Ok(mut worst) = self.worst.lock()
                && worst.is_none_or(|worst| worst.took < took)
            {
                *worst = Some(record);
            }
            if let Ok(mut last) = self.last.lock() {
                *last = Some(record);
            }
        }
    }

    /// The log line for a turn that took `took`: its branch and what it
    /// handled, then every part it timed.
    fn slow_turn_line(&self, turn: &Turn, took: Duration) -> String {
        let mut line = format!(
            "bun: agent loop turn took {} ms in {}",
            took.as_millis(),
            turn.describe()
        );
        let parts: Vec<String> = TurnPart::ALL
            .into_iter()
            .zip(self.parts.snapshot())
            .filter_map(|(part, took)| Some(format!("{} {} ms", part.label(), took?.as_millis())))
            .collect();
        if !parts.is_empty() {
            line.push_str(": ");
            line.push_str(&parts.join(", "));
        }
        line
    }

    /// The histogram as Mayo samples: cumulative `_bucket{branch,le}`, plus
    /// `_sum{branch}` and `_count{branch}`, for every branch that has run.
    pub fn samples(&self) -> Vec<CollectedMetric> {
        let mut samples = Vec::new();
        for branch in LoopBranch::ALL {
            let histogram = &self.branches[branch.index()];
            let counts = histogram.counts();
            let count: u64 = counts.iter().sum();
            if count == 0 {
                continue;
            }
            let labels = |extra: Option<String>| {
                let mut labels =
                    BTreeMap::from([("branch".to_string(), branch.label().to_string())]);
                if let Some(bound) = extra {
                    labels.insert("le".to_string(), bound);
                }
                labels
            };
            let mut cumulative = 0;
            for (bound, bucket) in BUCKET_BOUNDS.iter().zip(counts) {
                cumulative += bucket;
                samples.push(CollectedMetric {
                    key: MetricKey::with_labels(
                        format!("{TURN_METRIC}_bucket"),
                        labels(Some(bound.to_string())),
                    ),
                    value: cumulative as f64,
                });
            }
            samples.push(CollectedMetric {
                key: MetricKey::with_labels(
                    format!("{TURN_METRIC}_bucket"),
                    labels(Some("+Inf".to_string())),
                ),
                value: count as f64,
            });
            samples.push(CollectedMetric {
                key: MetricKey::with_labels(format!("{TURN_METRIC}_sum"), labels(None)),
                value: histogram.sum_nanos.load(Ordering::Relaxed) as f64 / 1e9,
            });
            samples.push(CollectedMetric {
                key: MetricKey::with_labels(format!("{TURN_METRIC}_count"), labels(None)),
                value: count as f64,
            });
        }
        samples
    }

    /// The longest turn so far, counting one still in progress: a turn stuck
    /// on a hung await never finishes, and it is exactly the one to report.
    #[cfg(test)]
    pub fn worst_turn(&self) -> Option<TurnRecord> {
        let finished = self.worst.lock().ok().and_then(|worst| *worst);
        let running = self
            .in_flight
            .lock()
            .ok()
            .and_then(|turn| *turn)
            .map(|turn| TurnRecord {
                branch: turn.branch,
                detail: turn.detail,
                took: turn.started.elapsed(),
                parts: self.parts.snapshot(),
            });
        match (finished, running) {
            (Some(finished), Some(running)) if running.took > finished.took => Some(running),
            (Some(finished), _) => Some(finished),
            (None, running) => running,
        }
    }

    /// The turn that finished last.
    #[cfg(test)]
    pub fn last_turn(&self) -> Option<TurnRecord> {
        self.last.lock().ok().and_then(|last| *last)
    }

    /// Forget the worst turn, so a scenario measures only what it provokes.
    #[cfg(test)]
    pub fn reset_worst_turn(&self) {
        if let Ok(mut worst) = self.worst.lock() {
            *worst = None;
        }
    }

    /// How many turns of `branch` have finished, so a test can wait for the
    /// loop to have taken some rather than for time to pass (#2801).
    #[cfg(test)]
    pub fn finished_turns(&self, branch: LoopBranch) -> u64 {
        self.branches[branch.index()].counts().iter().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_turns_counts_each_branch_apart() {
        let meter = LoopTurnMeter::new();
        assert_eq!(meter.finished_turns(LoopBranch::HealthTick), 0);
        for _ in 0..2 {
            meter.finish(meter.begin(LoopBranch::HealthTick, None));
        }
        let unfinished = meter.begin(LoopBranch::Command, Some("status"));
        assert_eq!(meter.finished_turns(LoopBranch::HealthTick), 2);
        assert_eq!(meter.finished_turns(LoopBranch::Command), 0);
        meter.finish(unfinished);
        assert_eq!(meter.finished_turns(LoopBranch::Command), 1);
    }

    #[test]
    fn a_turn_stamps_the_watchdogs_heartbeat_while_it_runs() {
        let meter = LoopTurnMeter::new();
        let heartbeat = meter.heartbeat();
        assert_eq!(heartbeat.current(), None);
        let turn = meter.begin(LoopBranch::DeployOp, Some("health_probe_result"));
        let stamp = heartbeat.current().unwrap();
        assert_eq!(stamp.branch, LoopBranch::DeployOp);
        assert_eq!(stamp.detail, Some("health_probe_result"));
        meter.finish(turn);
        assert_eq!(heartbeat.current(), None);
    }

    #[test]
    fn every_branch_round_trips_through_its_heartbeat_index() {
        for branch in LoopBranch::ALL {
            assert_eq!(LoopBranch::from_index(branch as u8), Some(branch));
        }
        assert_eq!(LoopBranch::from_index(u8::MAX), None);
    }

    fn value(samples: &[CollectedMetric], name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        samples
            .iter()
            .find(|sample| {
                sample.key.name.as_str() == name
                    && sample.key.labels.len() == labels.len()
                    && labels.iter().all(|(key, value)| {
                        sample.key.labels.get(*key).map(String::as_str) == Some(value)
                    })
            })
            .map(|sample| sample.value)
    }

    fn record(meter: &LoopTurnMeter, branch: LoopBranch, took: Duration) {
        let mut turn = meter.begin(branch, None);
        turn.started -= took;
        meter.finish(turn);
    }

    #[test]
    fn a_fresh_meter_exports_nothing() {
        assert!(LoopTurnMeter::new().samples().is_empty());
    }

    #[test]
    fn turns_land_in_cumulative_buckets_per_branch() {
        let meter = LoopTurnMeter::new();
        record(&meter, LoopBranch::Command, Duration::from_millis(3));
        record(&meter, LoopBranch::Command, Duration::from_millis(300));
        record(&meter, LoopBranch::HealthTick, Duration::from_secs(20));
        let samples = meter.samples();

        let bucket = |branch, le| {
            value(
                &samples,
                "bun_agent_loop_turn_seconds_bucket",
                &[("branch", branch), ("le", le)],
            )
        };
        assert_eq!(bucket("command", "0.001"), Some(0.0));
        assert_eq!(bucket("command", "0.005"), Some(1.0));
        assert_eq!(bucket("command", "0.25"), Some(1.0));
        assert_eq!(bucket("command", "0.5"), Some(2.0));
        assert_eq!(bucket("command", "+Inf"), Some(2.0));
        // Past the last bound only `+Inf` counts it.
        assert_eq!(bucket("health_tick", "10"), Some(0.0));
        assert_eq!(bucket("health_tick", "+Inf"), Some(1.0));
        assert_eq!(
            value(
                &samples,
                "bun_agent_loop_turn_seconds_count",
                &[("branch", "command")]
            ),
            Some(2.0)
        );
        let sum = value(
            &samples,
            "bun_agent_loop_turn_seconds_sum",
            &[("branch", "command")],
        )
        .unwrap();
        assert!((0.3..0.31).contains(&sum), "sum {sum}");
        // Branches that never ran export nothing.
        assert_eq!(bucket("snapshot", "+Inf"), None);
    }

    #[test]
    fn the_worst_turn_counts_one_still_in_progress() {
        let meter = LoopTurnMeter::new();
        record(&meter, LoopBranch::Command, Duration::from_millis(40));
        record(&meter, LoopBranch::DeployOp, Duration::from_millis(20));
        let worst = meter.worst_turn().unwrap();
        assert_eq!(worst.branch, LoopBranch::Command);

        let mut stuck = meter.begin(LoopBranch::HealthTick, None);
        stuck.started -= Duration::from_secs(3);
        *meter.in_flight.lock().unwrap() = Some(stuck);
        let worst = meter.worst_turn().unwrap();
        assert_eq!(worst.branch, LoopBranch::HealthTick);
        assert!(worst.took >= Duration::from_secs(3));

        meter.finish(stuck);
        meter.reset_worst_turn();
        assert!(meter.worst_turn().is_none());
    }

    /// The 0.2.0 soak logged `1902 ms in follow_up (consumer_sync)` and
    /// nothing else (#890): not which step, nor which await. A slow turn's
    /// line now names the parts it timed, in a fixed order.
    #[test]
    fn a_slow_turn_line_says_where_the_time_went() {
        let meter = LoopTurnMeter::new();
        let mut turn = meter.begin(LoopBranch::FollowUp, Some("consumer_sync/journal"));
        turn.started -= Duration::from_millis(1902);
        meter.add_part(TurnPart::FirewallSync, Duration::from_millis(300));
        meter.add_part(TurnPart::KernelLock, Duration::from_millis(120));
        meter.add_part(TurnPart::JournalWrite, Duration::from_millis(1400));
        meter.add_part(TurnPart::KernelLock, Duration::from_millis(80));
        assert_eq!(
            meter.slow_turn_line(&turn, Duration::from_millis(1902)),
            "bun: agent loop turn took 1902 ms in follow_up (consumer_sync/journal): \
             journal write 1400 ms, kernel lock wait 200 ms, firewall sync 300 ms"
        );
        meter.finish(turn);
        let last = meter.last_turn().unwrap();
        assert_eq!(
            last.part(TurnPart::JournalWrite),
            Some(Duration::from_millis(1400))
        );
        assert_eq!(
            last.part(TurnPart::KernelLock),
            Some(Duration::from_millis(200))
        );
        assert_eq!(last.part(TurnPart::ViewInstall), None);
    }

    /// The 0.2.1 candidate 9 soak logged `2493 ms in deploy_op
    /// (apply_network_pre_start)` and nothing else (#1266). A workload's
    /// start can wait for two fsync'd stores and the eBPF lock; its line
    /// now says which.
    #[test]
    fn a_slow_start_line_names_its_egress_owners_write() {
        let meter = LoopTurnMeter::new();
        let mut turn = meter.begin(LoopBranch::DeployOp, Some("apply_network_pre_start"));
        turn.started -= Duration::from_millis(2493);
        meter.add_part(TurnPart::KernelLock, Duration::from_millis(3));
        meter.add_part(TurnPart::EgressWrite, Duration::from_millis(1990));
        meter.add_part(TurnPart::JournalWrite, Duration::from_millis(500));
        assert_eq!(
            meter.slow_turn_line(&turn, Duration::from_millis(2493)),
            "bun: agent loop turn took 2493 ms in deploy_op (apply_network_pre_start): \
             journal write 500 ms, egress owners write 1990 ms, kernel lock wait 3 ms"
        );
        meter.finish(turn);
    }

    /// The 0.2.1 soak logged `4987 ms in deploy_op (health_probe_result):
    /// journal write 22 ms` (#1100): the other 4.96 s went to waiting for a
    /// write an earlier turn left in flight, and the line didn't say so.
    #[test]
    fn a_slow_turn_line_names_a_wait_for_a_write_in_flight() {
        let meter = LoopTurnMeter::new();
        let turn = meter.begin(LoopBranch::DeployOp, Some("health_probe_result"));
        meter.add_part(TurnPart::InFlightWrite, Duration::from_millis(4965));
        meter.add_part(TurnPart::JournalWrite, Duration::from_millis(22));
        assert_eq!(
            meter.slow_turn_line(&turn, Duration::from_millis(4987)),
            "bun: agent loop turn took 4987 ms in deploy_op (health_probe_result): \
             journal write 22 ms, wait for a write in flight 4965 ms"
        );
    }

    #[test]
    fn a_slow_turn_without_timed_parts_logs_as_before() {
        let meter = LoopTurnMeter::new();
        let turn = meter.begin(LoopBranch::Command, Some("status"));
        assert_eq!(
            meter.slow_turn_line(&turn, Duration::from_millis(300)),
            "bun: agent loop turn took 300 ms in command (status)"
        );
    }

    #[test]
    fn each_turn_starts_with_no_timed_parts() {
        let meter = LoopTurnMeter::new();
        let turn = meter.begin(LoopBranch::FollowUp, None);
        meter.add_part(TurnPart::JournalWrite, Duration::from_millis(400));
        meter.finish(turn);
        let turn = meter.begin(LoopBranch::HealthTick, None);
        meter.finish(turn);
        let last = meter.last_turn().unwrap();
        assert_eq!(last.branch, LoopBranch::HealthTick);
        assert_eq!(last.part(TurnPart::JournalWrite), None);
    }

    /// #1419: the 0.2.3 day run failed on "1 follow_up turn over the 1 s
    /// budget" on node 3, and no slow-turn line named it. No turn was slow.
    /// One scrape read the turn count, then a short turn finished, then the
    /// scrape read the buckets, so `le="1"` (105,877) came out above `+Inf`
    /// (105,876), and the soak checker counted the next, honest,
    /// scrape as a new slow turn. Each scrape must be one consistent
    /// histogram: buckets never shrink as `le` grows, and `+Inf` and `_count`
    /// are the same number, however turns finish while it's read.
    #[test]
    fn a_scrape_racing_finished_turns_is_one_consistent_histogram() {
        let meter = std::sync::Arc::new(LoopTurnMeter::new());
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let meter = meter.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    meter.branches[LoopBranch::FollowUp.index()].observe(Duration::from_millis(3));
                }
            })
        };
        let bounds: Vec<String> = BUCKET_BOUNDS
            .iter()
            .map(|bound| bound.to_string())
            .chain(["+Inf".to_string()])
            .collect();
        let mut torn = 0;
        for _ in 0..20_000 {
            let samples = meter.samples();
            let bucket = |le: &str| {
                value(
                    &samples,
                    "bun_agent_loop_turn_seconds_bucket",
                    &[("branch", "follow_up"), ("le", le)],
                )
            };
            let Some(total) = bucket("+Inf") else {
                continue;
            };
            let cumulative: Vec<f64> = bounds.iter().filter_map(|le| bucket(le)).collect();
            let count = value(
                &samples,
                "bun_agent_loop_turn_seconds_count",
                &[("branch", "follow_up")],
            );
            if cumulative.windows(2).any(|pair| pair[0] > pair[1]) || count != Some(total) {
                torn += 1;
            }
        }
        done.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert_eq!(torn, 0, "{torn} of 20,000 scrapes were torn");
    }
}
