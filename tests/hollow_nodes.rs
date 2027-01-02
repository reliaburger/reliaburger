//! A real council in front of a fleet of hollow nodes (#1401).
//!
//! Our biggest real cluster is three VMs. This binary puts a three-member
//! council (gossip, Raft, reporting, the HTTP API and the leader scheduler,
//! wired as `bun --cluster` wires them) in one process, and starts tens to
//! hundreds of hollow nodes in another: real agents whose runtime runs
//! nothing (`support/hollow.rs`). Keeping the council in a process of its
//! own is what lets the harness read the council's CPU and memory apart
//! from the fleet's.
//!
//! [`run_fleet`] measures, in order:
//!
//! - gossip convergence: every hollow node sees every other member, and
//!   the council lists them all as alive;
//! - scheduling: one apply of an app with a replica per hollow node, timed
//!   until every replica runs;
//! - API writes: twenty small applies one after another, sent by a client
//!   in a third process, so a fleet that saturates its own runtime can't
//!   slow the client down and pass that off as the council's latency
//!   (#1412);
//! - Raft commits: the council process writes a no-op config key through
//!   Raft every second and reports how long each commit took;
//! - churn: a share of the hollow nodes stops, the council notices, their
//!   replicas run elsewhere, and the nodes come back;
//! - the fleet process's own runtime lag: how late a 50 ms sleep wakes up,
//!   so a starved fleet shows up as one instead of as a slow cluster.
//!
//! Two tests run it. `make test-hollow` runs twenty hollow nodes and checks
//! the harness still works. `scripts/release/qualify-hollow-nodes.sh` runs
//! the measured sizes one at a time and keeps each JSON report.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use reliaburger::config::Config;
use reliaburger::council::types::RaftRequest;
use reliaburger::mustard::NodeState;
use reliaburger::mustard::stats::{PiggybackCounts, RumourClass, RumourCounts};
use reliaburger::relish::client::BunClient;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

#[path = "support/bun_process.rs"]
mod bun_process;
#[path = "support/cluster.rs"]
mod cluster_support;
#[path = "support/hollow.rs"]
mod hollow;
#[path = "support/host_lateness.rs"]
mod host_lateness;
use cluster_support::task_harness;

use cluster_support::{MembershipSource, WiredNodeOptions, local, start_wired_node};
use hollow::{FleetCounters, HollowNode, HollowSpec, PORTS_PER_NODE, start_hollow_node};

/// The council process reads its plan from these.
const COUNCIL_BASE_ENV: &str = "RELIABURGER_HOLLOW_COUNCIL_BASE";
const COUNCIL_SIZE_ENV: &str = "RELIABURGER_HOLLOW_COUNCIL_SIZE";
const COUNCIL_DIR_ENV: &str = "RELIABURGER_HOLLOW_COUNCIL_DIR";
/// The council process's first stdout line once it has a full council.
const READY: &str = "hollow-council-ready";
/// Each Raft probe: `hollow-probe <microseconds>` or `hollow-probe-error`.
const PROBE: &str = "hollow-probe";
/// Hollow nodes take their ports from here, outside the shared test range
/// (27000-30000) and below Linux's ephemeral range (from 32768), so a
/// `bind(0)` or an outgoing connection elsewhere on the host is never handed
/// one (#3030). That's room for 692 nodes; the measured fleets past that
/// widen it. `RELIABURGER_HOLLOW_PORTS=LOW-HIGH` moves it, away from
/// another process that binds ports in it on a shared host.
const HOLLOW_PORTS: (u16, u16) = (30_000, 32_768);
/// The API client process reads the council's API addresses
/// (comma-separated) and a directory of configs to apply from these.
const CLIENT_APIS_ENV: &str = "RELIABURGER_HOLLOW_CLIENT_APIS";
const CLIENT_CONFIGS_ENV: &str = "RELIABURGER_HOLLOW_CLIENT_CONFIGS";
/// Each apply the client process makes: `hollow-apply <microseconds>` or
/// `hollow-apply-error <why>`.
const APPLY: &str = "hollow-apply";
/// How long the client process waits for one apply.
const APPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// The fleet's runtime-lag probe sleeps this long and measures how late it
/// wakes.
const LAG_PROBE: Duration = Duration::from_millis(50);

/// The hollow port range: `RELIABURGER_HOLLOW_PORTS` or [`HOLLOW_PORTS`].
fn hollow_ports() -> (u16, u16) {
    std::env::var("RELIABURGER_HOLLOW_PORTS")
        .ok()
        .and_then(|range| {
            let (low, high) = range.split_once('-')?;
            Some((low.trim().parse().ok()?, high.trim().parse().ok()?))
        })
        .unwrap_or(HOLLOW_PORTS)
}
/// Above this one-minute load average the harness stops rather than measure
/// a host that's busy with something else. `RELIABURGER_HOLLOW_MAX_LOAD`
/// overrides it.
const MAX_LOAD: f64 = 40.0;

fn max_load() -> f64 {
    std::env::var("RELIABURGER_HOLLOW_MAX_LOAD")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(MAX_LOAD)
}

/// One fleet run.
#[derive(Debug, Clone, Serialize)]
pub struct FleetPlan {
    pub hollow_nodes: usize,
    pub council_members: usize,
    /// How many hollow nodes start at once.
    pub start_parallelism: usize,
    /// How often each hollow node reports (Bun's default is 5 s).
    pub report_interval_secs: u64,
    /// How long to watch the fleet with everything running.
    pub steady_secs: u64,
    /// Share of the hollow nodes to stop and restart, 0 for none.
    pub churn_fraction: f64,
    /// Stop the run once the host's load average passes [`max_load`]. A
    /// measurement needs a quiet host; a check that the harness works
    /// doesn't, and only waits longer on a busy one (#2955).
    pub stop_when_overloaded: bool,
}

/// Everything one run measured. Durations are in milliseconds.
#[derive(Debug, Default, Serialize)]
pub struct FleetReport {
    pub plan: Option<FleetPlan>,
    pub host: String,
    pub started_at_unix: u64,
    pub start_all_ms: u64,
    /// Last hollow node started → every hollow node sees every member.
    pub gossip_converged_ms: Option<u64>,
    /// Last hollow node started → the council lists every node alive.
    pub council_sees_all_ms: Option<u64>,
    /// Hollow nodes that saw every member alive when the harness stopped
    /// waiting for gossip.
    pub nodes_seeing_everyone: usize,
    /// Alive peers each hollow node saw then: the fewest and the median,
    /// out of `hollow_nodes + council_members - 1`.
    pub peers_seen_min: usize,
    pub peers_seen_median: usize,
    pub council_voters: usize,
    pub hollow_voters: usize,
    pub replicas: usize,
    /// The big apply, timed by the client process.
    pub apply_ms: Option<u64>,
    /// Apply returned → first replica running.
    pub first_replica_ms: Option<u64>,
    /// Apply returned → every replica running.
    pub all_replicas_ms: Option<u64>,
    /// The twenty small applies, timed by the client process.
    pub small_applies: Summary,
    pub raft_commit: Vec<PhaseLatency>,
    /// How late the fleet process's runtime woke a 50 ms sleep, per phase.
    /// A fleet that starves its own runtime shows up here.
    pub fleet_runtime_lag: Vec<RuntimeLag>,
    /// Every 5 s of the join: how far the slowest hollow nodes were from
    /// seeing everyone, and whether what they lacked was unknown to them
    /// or held as down (#1413).
    pub join_timeline: Vec<JoinSample>,
    /// Gossip publishes and suspicions per hollow node, per phase (#1413).
    pub gossip_activity: Vec<GossipActivity>,
    pub resources: Vec<PhaseResources>,
    pub churn: Option<ChurnReport>,
    /// Why the run stopped early, if it did.
    pub stopped: Option<String>,
}

/// Failure detection and rescheduling when part of the fleet stops.
#[derive(Debug, Default, Serialize)]
pub struct ChurnReport {
    pub stopped_nodes: usize,
    pub replicas_lost: usize,
    /// Nodes stopped → the council lists none of them alive.
    pub detected_ms: Option<u64>,
    /// Nodes stopped → every replica running again.
    pub rescheduled_ms: Option<u64>,
    /// Nodes restarted → the council lists them alive again.
    pub rejoined_ms: Option<u64>,
    /// Where the detection time goes (#2605).
    pub detection: Option<DetectionReport>,
}

/// Where failure detection spends its time (#2605): when each stopped node
/// is first held down somewhere in the fleet, when the fleet and the council
/// hold it down, and what the dissemination queues did meanwhile. Every
/// time is from the moment the harness began stopping nodes.
#[derive(Debug, Default, Serialize)]
pub struct DetectionReport {
    /// Stopping every victim took this long.
    pub stop_ms: u64,
    /// Hollow nodes still running, whose views the fleet times are over.
    pub observers: usize,
    /// Per stopped node: some running hollow node holds it Suspect or
    /// worse. `errors` counts stopped nodes it never happened for. Sampled
    /// every [`DETECTION_SAMPLE`].
    pub fleet_first_down: Summary,
    /// Per stopped node: some running hollow node holds it Dead.
    pub fleet_first_dead: Summary,
    /// Per stopped node: half the running hollow nodes hold it down.
    pub fleet_half_down: Summary,
    /// Per stopped node: every running hollow node holds it down.
    pub fleet_all_down: Summary,
    /// Per stopped node: the council stops listing it alive.
    pub council_not_alive: Summary,
    /// Per stopped node: the council lists it dead.
    pub council_dead: Summary,
    /// Every second: how many stopped nodes each milestone had reached.
    pub timeline: Vec<DetectionSample>,
    /// The running hollow nodes' dissemination queues, from the stop until
    /// the council listed none of the stopped nodes alive.
    pub rumour_queue: Option<RumourQueueReport>,
}

/// How many of the stopped nodes had reached each milestone at one moment.
#[derive(Debug, Default, Serialize)]
pub struct DetectionSample {
    pub at_ms: u64,
    pub fleet_some_down: usize,
    pub fleet_some_dead: usize,
    pub fleet_half_down: usize,
    pub fleet_all_down: usize,
    pub council_not_alive: usize,
    pub council_dead: usize,
}

/// The fleet's dissemination queues over one window (#2605), summed over
/// the hollow nodes running through it.
#[derive(Debug, Default, Serialize)]
pub struct RumourQueueReport {
    pub seconds: f64,
    pub nodes: usize,
    /// Datagrams that drew piggybacked updates, per node per second.
    pub datagrams_per_node_s: f64,
    /// Updates per datagram: at most `MAX_PIGGYBACK_UPDATES`, or
    /// `MAX_FAILURE_PIGGYBACK_UPDATES` of failure news.
    pub updates_per_datagram: f64,
    /// Share of datagrams that ran out of room with updates still queued.
    pub full_share: f64,
    /// Mean queue length as a datagram was built.
    pub mean_queue_depth: f64,
    /// `Dead` and `Left` rumours.
    pub down: RumourClassReport,
    /// `Suspect` rumours.
    pub suspect: RumourClassReport,
}

/// One class of failure rumour over a window, fleet-wide.
#[derive(Debug, Default, Serialize)]
pub struct RumourClassReport {
    pub queued: u64,
    pub first_sends: u64,
    pub first_send_wait_ms_mean: f64,
    /// The longest first-send wait any node has seen since it started, not
    /// only in this window.
    pub first_send_wait_ms_max: u64,
    pub waited_over_1s: u64,
    pub waited_over_5s: u64,
    pub sends: u64,
    pub spent: u64,
    pub superseded: u64,
    /// Rumours still queued at the window's end, as far as the counters
    /// tell: queued less spent and superseded.
    pub in_flight_at_end: u64,
}

impl RumourClassReport {
    fn between(before: RumourCounts, after: RumourCounts) -> Self {
        let delta = |pick: fn(&RumourCounts) -> u64| pick(&after).saturating_sub(pick(&before));
        let first_sends = delta(|c| c.first_sends);
        Self {
            queued: delta(|c| c.queued),
            first_sends,
            first_send_wait_ms_mean: delta(|c| c.first_send_wait_ms_total) as f64
                / first_sends.max(1) as f64,
            first_send_wait_ms_max: after.first_send_wait_ms_max,
            waited_over_1s: delta(|c| c.waited_over_1s),
            waited_over_5s: delta(|c| c.waited_over_5s),
            sends: delta(|c| c.sends),
            spent: delta(|c| c.spent),
            superseded: delta(|c| c.superseded),
            in_flight_at_end: after.queued.saturating_sub(after.spent + after.superseded),
        }
    }
}

/// The fleet's rumour and piggyback counters at one moment.
#[derive(Debug, Clone, Copy, Default)]
struct RumourTotals {
    at: Option<Instant>,
    nodes: usize,
    down: RumourCounts,
    suspect: RumourCounts,
    piggyback: PiggybackCounts,
}

fn add_rumours(total: &mut RumourCounts, one: RumourCounts) {
    total.queued += one.queued;
    total.first_sends += one.first_sends;
    total.first_send_wait_ms_total += one.first_send_wait_ms_total;
    total.first_send_wait_ms_max = total.first_send_wait_ms_max.max(one.first_send_wait_ms_max);
    total.waited_over_1s += one.waited_over_1s;
    total.waited_over_5s += one.waited_over_5s;
    total.sends += one.sends;
    total.spent += one.spent;
    total.superseded += one.superseded;
}

impl RumourQueueReport {
    fn between(before: RumourTotals, after: RumourTotals) -> Self {
        let seconds = match (before.at, after.at) {
            (Some(start), Some(end)) => end.duration_since(start).as_secs_f64().max(0.001),
            _ => 0.001,
        };
        let datagrams = after
            .piggyback
            .datagrams
            .saturating_sub(before.piggyback.datagrams);
        let per_datagram = |pick: fn(&PiggybackCounts) -> u64| {
            pick(&after.piggyback).saturating_sub(pick(&before.piggyback)) as f64
                / datagrams.max(1) as f64
        };
        Self {
            seconds,
            nodes: after.nodes,
            datagrams_per_node_s: datagrams as f64 / seconds / after.nodes.max(1) as f64,
            updates_per_datagram: per_datagram(|p| p.updates),
            full_share: per_datagram(|p| p.full),
            mean_queue_depth: per_datagram(|p| p.queue_depth_total),
            down: RumourClassReport::between(before.down, after.down),
            suspect: RumourClassReport::between(before.suspect, after.suspect),
        }
    }
}

/// Percentiles of a set of samples, in milliseconds.
#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub count: usize,
    pub errors: usize,
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p99: Option<f64>,
    pub max: Option<f64>,
}

impl Summary {
    fn of(mut samples: Vec<f64>, errors: usize) -> Self {
        samples.sort_by(f64::total_cmp);
        let at = |q: f64| -> Option<f64> {
            if samples.is_empty() {
                return None;
            }
            let index = ((samples.len() as f64 * q).ceil() as usize).clamp(1, samples.len()) - 1;
            Some(samples[index])
        };
        Self {
            count: samples.len(),
            errors,
            p50: at(0.50),
            p90: at(0.90),
            p99: at(0.99),
            max: samples.last().copied(),
        }
    }
}

/// The fleet's view of its own membership at one moment of the join.
#[derive(Debug, Default, Serialize)]
pub struct JoinSample {
    /// Since the last hollow node started.
    pub at_ms: u64,
    /// Hollow nodes that see every member alive.
    pub converged: usize,
    /// The fewest live peers any hollow node sees.
    pub alive_min: usize,
    /// The fewest peers any hollow node holds in any state.
    pub known_min: usize,
    /// Hollow nodes that hold every member but some as down: what they lack
    /// is a refutation, not a member.
    pub holding_down: usize,
}

/// What the hollow nodes' gossip did over one phase, per node per second.
#[derive(Debug, Default, Serialize)]
pub struct GossipActivity {
    pub phase: &'static str,
    pub seconds: f64,
    /// Snapshots published to each node's live-membership watch.
    pub membership_publishes_per_node_s: f64,
    /// Directories published to each node's directory watch.
    pub directory_publishes_per_node_s: f64,
    /// Suspicions raised, across the whole fleet, per second.
    pub suspicions_per_s: f64,
}

/// How late a runtime woke a [`LAG_PROBE`] sleep over one phase.
#[derive(Debug, Default, Serialize)]
pub struct RuntimeLag {
    pub phase: &'static str,
    /// Sleeps the probe finished.
    pub probes: usize,
    /// How late they woke, added up and the latest, in milliseconds.
    pub late_ms_total: f64,
    pub late_ms_max: f64,
}

#[derive(Debug, Serialize)]
pub struct PhaseLatency {
    pub phase: &'static str,
    pub latency: Summary,
}

/// CPU and memory of both processes over one phase.
#[derive(Debug, Serialize)]
pub struct PhaseResources {
    pub phase: &'static str,
    pub seconds: f64,
    /// CPU time over wall time, as a percentage of one core.
    pub council_cpu_percent: f64,
    pub council_rss_mb_max: f64,
    pub fleet_cpu_percent: f64,
    pub fleet_rss_mb_max: f64,
    pub load_average_max: f64,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Twenty hollow nodes join a three-member council, take a replica each,
/// and come back after a quarter of them stops. A check that the harness
/// works, not a measurement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts a council process and twenty hollow nodes; run with make test-hollow"]
async fn twenty_hollow_nodes_join_a_three_member_council_and_run_a_replica_each() {
    let report = run_fleet(FleetPlan {
        hollow_nodes: 20,
        council_members: 3,
        start_parallelism: 10,
        report_interval_secs: 1,
        steady_secs: 3,
        churn_fraction: 0.25,
        stop_when_overloaded: false,
    })
    .await;
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    assert_eq!(report.stopped, None, "the run stopped early");
    assert!(
        report.gossip_converged_ms.is_some(),
        "gossip never converged"
    );
    assert!(
        report.council_sees_all_ms.is_some(),
        "council never saw all"
    );
    assert_eq!(report.council_voters, 3, "the council isn't three voters");
    assert_eq!(report.hollow_voters, 0, "a hollow node became a voter");
    assert!(report.all_replicas_ms.is_some(), "replicas never all ran");
    assert_eq!(report.small_applies.errors, 0, "an apply failed");
    assert!(
        report
            .raft_commit
            .iter()
            .any(|phase| phase.latency.count > 0),
        "the council reported no Raft commits"
    );
    let churn = report.churn.expect("churn ran");
    assert_eq!(churn.stopped_nodes, 5);
    assert!(
        churn.detected_ms.is_some(),
        "council never noticed the stop"
    );
    assert!(
        churn.rescheduled_ms.is_some(),
        "lost replicas never came back"
    );
    assert!(churn.rejoined_ms.is_some(), "stopped nodes never rejoined");
}

/// A hundred hollow nodes running a thousand apps: `GET /v1/cluster/summary`
/// stays one bounded answer and arrives inside the one second `relish
/// status` has, with every section complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts a council process and a hundred hollow nodes; run with make test-hollow"]
async fn a_hundred_hollow_nodes_and_a_thousand_apps_summarise_within_a_second() {
    const NODES: usize = 100;
    const APPS: usize = 1000;
    const BUDGET: Duration = Duration::from_secs(1);
    let (low, high) = hollow_ports();
    let blocks = hollow::free_blocks(NODES, low, high);
    assert_eq!(blocks.len(), NODES, "not enough free port blocks");
    let council = CouncilProcess::start(3);
    let mut fleet = Fleet {
        marks: Vec::new(),
        nodes: (0..NODES).map(|_| None).collect(),
        blocks,
        counters: Arc::new(FleetCounters::default()),
        data: tempfile::tempdir().unwrap(),
        seeds: council.seeds(),
        report_interval_secs: 1,
    };
    let all: Vec<usize> = (0..NODES).collect();
    fleet.start(&all, 25).await.unwrap();
    let wait = Duration::from_secs(180);
    let council_ref = &council;
    let joined = time_until(wait, Duration::from_millis(250), move || async move {
        council_ref
            .nodes()
            .await
            .is_some_and(|nodes| alive_names(&nodes).len() >= NODES + 3)
    })
    .await;
    assert!(
        joined.is_some(),
        "the council never listed every node alive"
    );

    // Ten applies of a hundred one-replica apps each.
    for batch in 0..APPS / 100 {
        let mut toml = String::new();
        for app in batch * 100..(batch + 1) * 100 {
            toml.push_str(&format!(
                "[app.summary-{app:04}]\nimage = \"hollow/summary:1\"\nreplicas = 1\n\n\
                 [app.summary-{app:04}.placement]\nrequired = [\"role=hollow\"]\n\n"
            ));
        }
        let config = Config::parse(&toml).unwrap();
        tokio::time::timeout(Duration::from_secs(60), council.api[0].apply(&config))
            .await
            .expect("an apply timed out")
            .expect("an apply failed");
    }
    let view = &fleet;
    let placed = time_until(wait, Duration::from_millis(200), move || async move {
        view.running().await >= APPS
    })
    .await;
    assert!(
        placed.is_some(),
        "only {} of {APPS} replicas ran",
        fleet.running().await
    );

    // Each node's share reads its agent's published status, which trails
    // the runtime by a tick; wait for the summary to see every replica.
    let client = &council.api[0];
    let caught_up = time_until(
        Duration::from_secs(60),
        Duration::from_millis(500),
        || async {
            client.cluster_summary().await.is_ok_and(|summary| {
                summary
                    .apps
                    .value
                    .is_some_and(|apps| apps.running as usize >= APPS)
            })
        },
    )
    .await;
    assert!(
        caught_up.is_some(),
        "the summary never saw every app running"
    );

    let mut timings = Vec::new();
    let mut last = None;
    let host = host_lateness::HostLateness::start();
    for _ in 0..5 {
        let started = Instant::now();
        let summary = client.cluster_summary().await.expect("the summary failed");
        timings.push(started.elapsed());
        last = Some(summary);
    }
    let lateness = host.worst();
    drop(host);
    let summary = last.unwrap();
    let slowest = timings.iter().max().copied().unwrap();
    let json = serde_json::to_string(&summary).unwrap();
    println!(
        "{}",
        serde_json::json!({
            "nodes": NODES + 3,
            "apps": APPS,
            "summary_ms": timings.iter().map(|t| t.as_secs_f64() * 1000.0).collect::<Vec<_>>(),
            "summary_bytes": json.len(),
        })
    );
    for index in 0..fleet.nodes.len() {
        fleet.stop(index).await;
    }
    council.stop();

    // The budget is relish's own second. A host too busy to run a thread
    // on time stretches every answer by its stall, which says nothing about
    // the summary, so the stall the probe saw is added to the budget. On a
    // quiet host that is a millisecond or so (#2801).
    assert!(
        slowest < BUDGET + lateness,
        "the slowest summary took {slowest:?}, with the host up to {lateness:?} late"
    );
    let nodes = summary.nodes.value.as_ref().unwrap();
    assert_eq!(nodes.alive as usize, NODES + 3);
    let apps = summary.apps.value.as_ref().unwrap();
    assert!(apps.total as usize >= APPS);
    assert_eq!(apps.worst.len(), 0, "{:?}", apps.worst);
    for (name, source) in [
        ("nodes", summary.nodes.source),
        ("council", summary.council.source),
        ("apps", summary.apps.source),
        ("instances", summary.instances.source),
        ("capacity", summary.capacity.source),
        ("versions", summary.versions.source),
    ] {
        assert_eq!(
            source,
            reliaburger::bun::summary::Source::Complete,
            "{name}: {json}"
        );
    }
    // Counts, not rows: the answer doesn't grow with the cluster.
    assert!(json.len() < 8 * 1024, "{} bytes", json.len());
}

/// The measured run: `RELIABURGER_HOLLOW_NODES` hollow nodes (default 100),
/// with the JSON report written to `RELIABURGER_HOLLOW_REPORT`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, not a check; run through scripts/release/qualify-hollow-nodes.sh"]
async fn hollow_fleet_measurement() {
    let read =
        |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_string());
    let plan = FleetPlan {
        hollow_nodes: read("RELIABURGER_HOLLOW_NODES", "100").parse().unwrap(),
        council_members: read("RELIABURGER_HOLLOW_COUNCIL", "3").parse().unwrap(),
        start_parallelism: read("RELIABURGER_HOLLOW_PARALLELISM", "25")
            .parse()
            .unwrap(),
        report_interval_secs: read("RELIABURGER_HOLLOW_REPORT_INTERVAL", "5")
            .parse()
            .unwrap(),
        steady_secs: read("RELIABURGER_HOLLOW_STEADY_SECS", "60")
            .parse()
            .unwrap(),
        churn_fraction: read("RELIABURGER_HOLLOW_CHURN", "0.1").parse().unwrap(),
        stop_when_overloaded: true,
    };
    let report = run_fleet(plan).await;
    let json = serde_json::to_string_pretty(&report).unwrap();
    println!("{json}");
    if let Ok(path) = std::env::var("RELIABURGER_HOLLOW_REPORT") {
        std::fs::write(&path, &json).unwrap();
    }
    // The report is written first, so a failed run can still be read.
    assert!(
        report.apply_ms.is_some(),
        "the run stopped before its first apply: {:?}",
        report.stopped
    );
}

/// The council half of a fleet run, in a process of its own. `run_fleet`
/// starts `hollow_council_member` with the plan in its environment, and
/// stops it by closing its stdin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "subprocess fixture for run_fleet's council"]
async fn hollow_council_member() {
    reliaburger::diag::start().unwrap();
    let base: u16 = std::env::var(COUNCIL_BASE_ENV)
        .expect("run_fleet sets the council's base port")
        .parse()
        .unwrap();
    let size: usize = std::env::var(COUNCIL_SIZE_ENV).unwrap().parse().unwrap();
    let root = PathBuf::from(std::env::var(COUNCIL_DIR_ENV).unwrap());
    let shutdown = CancellationToken::new();

    let mut members = Vec::new();
    for index in 0..size {
        let gossip_port = base + PORTS_PER_NODE * index as u16;
        members.push(
            start_wired_node(WiredNodeOptions {
                name: format!("council-{index}"),
                gossip_port,
                seeds: if index == 0 {
                    vec![]
                } else {
                    vec![local(base)]
                },
                shutdown: shutdown.clone(),
                data_root: root.clone(),
                stale_report_timeout_secs: 30,
                stale_node_grace: None,
                metrics_rollup: None,
                scheduler: Some(reliaburger::config::node::ReconstructionSection {
                    report_threshold_percent: 95,
                    learning_period_timeout_secs: 2,
                    large_cluster_timeout_secs: 4,
                    large_cluster_node_count: 5000,
                }),
                lease_reaper: true,
                membership: MembershipSource::Gossip,
                service_identity: None,
                operator_token: None,
                fault_injection: false,
                labels: [("role".to_string(), "council".to_string())].into(),
                keep_data_dir: false,
                task_arrays: None,
                task_arrays_on_agent_budget: None,
                process_only: false,
                council_size_cap: Some(size),
                node_identity: None,
                producer_release: false,
            })
            .await,
        );
    }

    let seated =
        cluster_support::wait_until(Duration::from_secs(60), Duration::from_millis(100), || {
            members.iter().any(|member| {
                let metrics = member.metrics_rx.borrow();
                metrics.current_leader == Some(metrics.id)
                    && metrics.membership_config.membership().voter_ids().count() == size
            })
        })
        .await;
    assert!(seated, "the council never seated {size} voters");
    println!("{READY}");
    std::io::stdout().flush().unwrap();

    // Closing stdin is the parent's only way to say stop, and it also
    // happens when the parent dies, so no council outlives its harness.
    let stdin_closed = CancellationToken::new();
    let closed = stdin_closed.clone();
    std::thread::spawn(move || {
        let mut sink = String::new();
        while std::io::stdin()
            .read_line(&mut sink)
            .is_ok_and(|read| read > 0)
        {}
        closed.cancel();
    });

    let mut probe = 0u64;
    loop {
        tokio::select! {
            _ = stdin_closed.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let Some(leader) = members.iter().find(|member| *member.thinks_leader.borrow()) else {
            println!("{PROBE}-error no leader");
            continue;
        };
        probe += 1;
        let started = Instant::now();
        let write = leader.council.write(RaftRequest::ConfigSet {
            key: "hollow.probe".to_string(),
            value: probe.to_string(),
        });
        match tokio::time::timeout(Duration::from_secs(10), write).await {
            Ok(Ok(_)) => println!("{PROBE} {}", started.elapsed().as_micros()),
            Ok(Err(error)) => println!("{PROBE}-error {error}"),
            Err(_) => println!("{PROBE}-error timed out"),
        }
    }
    shutdown.cancel();
    drop(members);
}

/// The harness's API client, in a process of its own (#1412). `measure`
/// starts `hollow_api_client` with the council's API addresses and a
/// directory of configs; it applies them in name order, round robin over
/// the addresses, and prints how long each took. In the fleet's process the
/// client shared a runtime with hundreds of hollow agents, and timed their
/// starvation as well as the council's answer.
#[tokio::test(flavor = "current_thread")]
#[ignore = "subprocess fixture for run_fleet's API client"]
async fn hollow_api_client() {
    let apis: Vec<BunClient> = std::env::var(CLIENT_APIS_ENV)
        .expect("measure sets the council's API addresses")
        .split(',')
        .map(BunClient::new)
        .collect();
    let mut configs: Vec<PathBuf> = std::fs::read_dir(std::env::var(CLIENT_CONFIGS_ENV).unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    configs.sort();
    for (index, path) in configs.iter().enumerate() {
        let config = Config::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
        let client = &apis[index % apis.len()];
        let started = Instant::now();
        match tokio::time::timeout(APPLY_TIMEOUT, client.apply(&config)).await {
            Ok(Ok(_)) => println!("{APPLY} {}", started.elapsed().as_micros()),
            Ok(Err(error)) => println!("{APPLY}-error {error}"),
            Err(_) => println!("{APPLY}-error timed out"),
        }
        std::io::stdout().flush().unwrap();
    }
}

// ---------------------------------------------------------------------------
// The council process, seen from the harness
// ---------------------------------------------------------------------------

/// What the harness reads from the council process's stdout.
enum CouncilLine {
    Probe(Instant, Option<f64>),
}

struct CouncilProcess {
    child: Child,
    /// Dropping this closes the council's stdin, which stops it.
    stdin: Option<ChildStdin>,
    lines: std_mpsc::Receiver<CouncilLine>,
    api: Vec<BunClient>,
    /// The members' API addresses, for the client process.
    api_urls: Vec<String>,
    _data: tempfile::TempDir,
    _ports: bun_process::PortBlockReservation,
}

/// Where the council process's own log goes: the file
/// `RELIABURGER_HOLLOW_COUNCIL_LOG` names, or nowhere.
fn council_log() -> Stdio {
    std::env::var_os("RELIABURGER_HOLLOW_COUNCIL_LOG")
        .and_then(|path| std::fs::File::create(path).ok())
        .map_or_else(Stdio::null, Stdio::from)
}

impl CouncilProcess {
    fn start(size: usize) -> Self {
        let ports = bun_process::reserve_port_block_lease(PORTS_PER_NODE * size as u16);
        let data = tempfile::tempdir().unwrap();
        let base = ports.base;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hollow_council_member",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(COUNCIL_BASE_ENV, base.to_string())
            .env(COUNCIL_SIZE_ENV, size.to_string())
            .env(COUNCIL_DIR_ENV, data.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(council_log())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (ready_tx, ready_rx) = std_mpsc::channel();
        let (lines_tx, lines) = std_mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let now = Instant::now();
                // libtest prints "test hollow_council_member ... " without a
                // newline before the test's own first line.
                if line.ends_with(READY) {
                    let _ = ready_tx.send(());
                } else if let Some(rest) = line.find(PROBE).map(|at| &line[at + PROBE.len()..]) {
                    let micros = rest.strip_prefix(' ').and_then(|v| v.parse::<f64>().ok());
                    let _ = lines_tx.send(CouncilLine::Probe(now, micros.map(|us| us / 1000.0)));
                }
            }
        });
        ready_rx
            .recv_timeout(Duration::from_secs(120))
            .expect("the council process never seated its council");
        let api_urls: Vec<String> = (0..size)
            .map(|index| {
                format!(
                    "http://127.0.0.1:{}",
                    base + PORTS_PER_NODE * index as u16 + 3
                )
            })
            .collect();
        let api = api_urls.iter().map(|url| BunClient::new(url)).collect();
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
            api,
            api_urls,
            _data: data,
            _ports: ports,
        }
    }

    fn seeds(&self) -> Vec<std::net::SocketAddr> {
        vec![local(self._ports.base)]
    }

    /// Apply `configs` in order from the client process, and say how long
    /// each took in milliseconds, `None` for one that failed.
    async fn apply_from_outside(&self, configs: Vec<String>) -> Result<Vec<Option<f64>>, String> {
        let apis = self.api_urls.join(",");
        tokio::task::spawn_blocking(move || run_api_client(&apis, &configs))
            .await
            .map_err(|error| format!("the API client task failed: {error}"))?
    }

    /// The council's view of the cluster, from whichever member answers.
    async fn nodes(&self) -> Option<Vec<reliaburger::bun::agent::NodeStatus>> {
        for client in &self.api {
            if let Ok(Ok(nodes)) =
                tokio::time::timeout(Duration::from_secs(10), client.nodes()).await
            {
                return Some(nodes);
            }
        }
        None
    }

    fn stop(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start `hollow_api_client` on `configs` against `apis`, wait for it, and
/// read one timing per config from its stdout.
fn run_api_client(apis: &str, configs: &[String]) -> Result<Vec<Option<f64>>, String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    for (index, config) in configs.iter().enumerate() {
        std::fs::write(directory.path().join(format!("{index:04}.toml")), config)
            .map_err(|error| error.to_string())?;
    }
    let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
    command
        .args([
            "--exact",
            "hollow_api_client",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CLIENT_APIS_ENV, apis)
        .env(CLIENT_CONFIGS_ENV, directory.path())
        .stderr(Stdio::inherit());
    // A thousand nodes hold more than 10,240 descriptors, and macOS's
    // posix_spawn refuses to hand a child one numbered that high (EBADF).
    // With a `pre_exec` hook std forks and execs instead.
    // SAFETY: the hook runs in the child between fork and exec and does
    // nothing, so it touches no lock or memory the fork may have caught
    // half-changed.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || Ok(()));
    }
    let output = command
        .output()
        .map_err(|error| format!("the API client didn't start: {error}"))?;
    let timings = parse_applies(&String::from_utf8_lossy(&output.stdout));
    if timings.len() != configs.len() {
        return Err(format!(
            "the API client reported {} of {} applies",
            timings.len(),
            configs.len()
        ));
    }
    Ok(timings)
}

/// The client process's apply lines, in order: milliseconds, or `None` for
/// a failure. libtest prints "test hollow_api_client ... " without a
/// newline before the first one.
fn parse_applies(stdout: &str) -> Vec<Option<f64>> {
    stdout
        .lines()
        .filter_map(|line| line.find(APPLY).map(|at| &line[at + APPLY.len()..]))
        .map(|rest| {
            rest.strip_prefix(' ')
                .and_then(|micros| micros.parse::<f64>().ok())
                .map(|micros| micros / 1000.0)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Fleet runtime lag
// ---------------------------------------------------------------------------

/// Sleeps [`LAG_PROBE`] over and over on the fleet's runtime and adds up
/// how late each sleep wakes, per phase, until `stop` is cancelled. The
/// first record's profile (#1412) found this process's sleeps waking
/// seconds late at 1,000 nodes while the council's didn't.
fn spawn_lag_probe(
    phase: Arc<AtomicUsize>,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<Vec<RuntimeLag>> {
    tokio::spawn(async move {
        let mut lag: Vec<RuntimeLag> = PHASES
            .iter()
            .map(|name| RuntimeLag {
                phase: name,
                ..RuntimeLag::default()
            })
            .collect();
        loop {
            let started = Instant::now();
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(LAG_PROBE) => {}
            }
            let late = started.elapsed().saturating_sub(LAG_PROBE).as_secs_f64() * 1000.0;
            let entry = &mut lag[phase.load(Ordering::Relaxed)];
            entry.probes += 1;
            entry.late_ms_total += late;
            entry.late_ms_max = entry.late_ms_max.max(late);
        }
        lag.retain(|entry| entry.probes > 0);
        lag
    })
}

// ---------------------------------------------------------------------------
// Resource sampling
// ---------------------------------------------------------------------------

/// One `ps` reading of a process: resident memory and total CPU time.
#[derive(Debug, Clone, Copy)]
struct ProcessSample {
    rss_mb: f64,
    cpu_secs: f64,
}

/// `ps -o rss=,time=` for `pid`.
fn sample_process(pid: u32) -> Option<ProcessSample> {
    let output = Command::new("ps")
        .args(["-o", "rss=,time=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split_whitespace();
    let rss_kb: f64 = fields.next()?.parse().ok()?;
    Some(ProcessSample {
        rss_mb: rss_kb / 1024.0,
        cpu_secs: parse_cpu_time(fields.next()?)?,
    })
}

/// `ps` CPU time: `[[dd-]hh:]mm:ss[.ss]`.
fn parse_cpu_time(text: &str) -> Option<f64> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<f64>().ok()?, clock),
        None => (0.0, text),
    };
    let mut seconds = 0.0;
    for part in clock.split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(days * 86_400.0 + seconds)
}

/// The host's one-minute load average.
fn load_average() -> Option<f64> {
    if let Ok(text) = std::fs::read_to_string("/proc/loadavg") {
        return text.split_whitespace().next()?.parse().ok();
    }
    let output = Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()?;
    // "{ 2.68 2.89 2.74 }"
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find_map(|field| field.parse().ok())
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    at: Instant,
    phase: usize,
    council: Option<ProcessSample>,
    fleet: Option<ProcessSample>,
    load: Option<f64>,
}

const PHASES: [&str; 6] = ["council-alone", "join", "deploy", "steady", "churn", "done"];

/// Samples both processes every second on a thread of its own, because
/// `ps` blocks.
struct Sampler {
    phase: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    overloaded: Arc<AtomicBool>,
    readings: std::thread::JoinHandle<Vec<Reading>>,
}

impl Sampler {
    /// Start sampling; past a one-minute load average of `limit`, if there
    /// is one, the sampler marks the host overloaded.
    fn start(council_pid: u32, limit: Option<f64>) -> Self {
        let phase = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let overloaded = Arc::new(AtomicBool::new(false));
        let (thread_phase, thread_stop, thread_overloaded) = (
            Arc::clone(&phase),
            Arc::clone(&stop),
            Arc::clone(&overloaded),
        );
        let readings = std::thread::spawn(move || {
            let mut readings = Vec::new();
            while !thread_stop.load(Ordering::Relaxed) {
                let load = load_average();
                if load.zip(limit).is_some_and(|(load, limit)| load > limit) {
                    thread_overloaded.store(true, Ordering::Relaxed);
                }
                readings.push(Reading {
                    at: Instant::now(),
                    phase: thread_phase.load(Ordering::Relaxed),
                    council: sample_process(council_pid),
                    fleet: sample_process(std::process::id()),
                    load,
                });
                std::thread::sleep(Duration::from_secs(1));
            }
            readings
        });
        Self {
            phase,
            stop,
            overloaded,
            readings,
        }
    }

    fn enter(&self, phase: &str) {
        let index = PHASES.iter().position(|name| *name == phase).unwrap();
        self.phase.store(index, Ordering::Relaxed);
    }

    /// The phase index the sampler is in, shared with the lag probe.
    fn phase(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.phase)
    }

    fn overloaded(&self) -> bool {
        self.overloaded.load(Ordering::Relaxed)
    }

    fn finish(self) -> Vec<Reading> {
        self.stop.store(true, Ordering::Relaxed);
        self.readings.join().unwrap()
    }
}

fn summarise_resources(readings: &[Reading]) -> Vec<PhaseResources> {
    let mut phases = Vec::new();
    for (index, name) in PHASES.iter().enumerate() {
        let in_phase: Vec<&Reading> = readings.iter().filter(|r| r.phase == index).collect();
        let (Some(first), Some(last)) = (in_phase.first(), in_phase.last()) else {
            continue;
        };
        let seconds = last.at.duration_since(first.at).as_secs_f64();
        let cpu = |pick: fn(&Reading) -> Option<ProcessSample>| -> f64 {
            match (pick(first), pick(last)) {
                (Some(a), Some(b)) if seconds > 0.0 => 100.0 * (b.cpu_secs - a.cpu_secs) / seconds,
                _ => 0.0,
            }
        };
        let rss = |pick: fn(&Reading) -> Option<ProcessSample>| -> f64 {
            in_phase
                .iter()
                .filter_map(|r| pick(r))
                .map(|s| s.rss_mb)
                .fold(0.0, f64::max)
        };
        phases.push(PhaseResources {
            phase: name,
            seconds,
            council_cpu_percent: cpu(|r| r.council),
            council_rss_mb_max: rss(|r| r.council),
            fleet_cpu_percent: cpu(|r| r.fleet),
            fleet_rss_mb_max: rss(|r| r.fleet),
            load_average_max: in_phase.iter().filter_map(|r| r.load).fold(0.0, f64::max),
        });
    }
    phases
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

fn millis(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

fn host_name() -> String {
    let model = Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::consts::OS.to_string());
    format!(
        "{model}, {} logical CPUs",
        std::thread::available_parallelism().map_or(0, |n| n.get())
    )
}

/// Poll `check` every `every` until it holds or `timeout` passes, and say
/// how long it took.
async fn time_until<F, Fut>(timeout: Duration, every: Duration, mut check: F) -> Option<Duration>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let started = Instant::now();
    loop {
        if check().await {
            return Some(started.elapsed());
        }
        if started.elapsed() > timeout {
            return None;
        }
        tokio::time::sleep(every).await;
    }
}

struct Fleet {
    /// Gossip counters at the start of each phase: the phase, when, the
    /// totals over the running nodes, and how many were running.
    marks: Vec<(&'static str, Instant, [u64; 3], usize)>,
    nodes: Vec<Option<HollowNode>>,
    /// Each node's leased port block, held for the fleet's life.
    blocks: Vec<bun_process::PortBlockReservation>,
    counters: Arc<FleetCounters>,
    data: tempfile::TempDir,
    seeds: Vec<std::net::SocketAddr>,
    report_interval_secs: u64,
}

fn hollow_name(index: usize) -> String {
    format!("hollow-{index:04}")
}

impl Fleet {
    fn spec(&self, index: usize) -> HollowSpec {
        HollowSpec {
            name: hollow_name(index),
            gossip_port: self.blocks[index].base,
            seeds: self.seeds.clone(),
            data_root: self.data.path().to_path_buf(),
            cpu_millicores: 8_000,
            memory_mb: 16_384,
            labels: [("role".to_string(), "hollow".to_string())].into(),
            counters: Arc::clone(&self.counters),
            report_interval_secs: self.report_interval_secs,
        }
    }

    /// Start the nodes at `indices`, `parallelism` at a time.
    async fn start(&mut self, indices: &[usize], parallelism: usize) -> Result<(), String> {
        for batch in indices.chunks(parallelism.max(1)) {
            let started = futures_util::future::join_all(
                batch
                    .iter()
                    .map(|index| start_hollow_node(self.spec(*index))),
            )
            .await;
            for (index, node) in batch.iter().zip(started) {
                let node =
                    node.map_err(|error| format!("{} didn't start: {error}", hollow_name(*index)))?;
                self.nodes[*index] = Some(node);
            }
        }
        Ok(())
    }

    /// Stop the node at `index` as if its host died, and say how many
    /// replicas it took with it. Its traffic stops first, so the council
    /// learns of it the way it learns of a crash: gossip suspects the node
    /// and then declares it dead, rather than hearing it leave.
    async fn stop(&mut self, index: usize) -> usize {
        let Some(node) = self.nodes[index].take() else {
            return 0;
        };
        node.gate.quiesce();
        let lost = node.grill.running().await;
        node.shutdown.cancel();
        drop(node);
        lost
    }

    /// The running nodes' rumour and piggyback counters, summed (#2605).
    fn rumour_totals(&self) -> RumourTotals {
        let mut totals = RumourTotals {
            at: Some(Instant::now()),
            ..RumourTotals::default()
        };
        for node in self.nodes.iter().flatten() {
            totals.nodes += 1;
            add_rumours(
                &mut totals.down,
                node.gossip.rumour_counts(RumourClass::Down),
            );
            add_rumours(
                &mut totals.suspect,
                node.gossip.rumour_counts(RumourClass::Suspect),
            );
            let piggyback = node.gossip.piggyback_counts();
            totals.piggyback.datagrams += piggyback.datagrams;
            totals.piggyback.updates += piggyback.updates;
            totals.piggyback.full += piggyback.full;
            totals.piggyback.queue_depth_total += piggyback.queue_depth_total;
        }
        totals
    }

    /// Every running node's roster watch.
    fn rosters(&self) -> Vec<Roster> {
        self.nodes
            .iter()
            .flatten()
            .map(|node| node.roster_rx.clone())
            .collect()
    }

    /// Record the gossip counters as `phase` starts.
    fn mark(&mut self, phase: &'static str) {
        let mut totals = [0u64; 3];
        let mut running = 0;
        for node in self.nodes.iter().flatten() {
            totals[0] += node.gossip.membership_publishes();
            totals[1] += node.gossip.directory_publishes();
            totals[2] += node.gossip.suspicions();
            running += 1;
        }
        self.marks.push((phase, Instant::now(), totals, running));
    }

    /// Per-phase rates from the marks. A node stopped in a phase takes its
    /// counters with it, so a phase that stopped nodes reads low.
    fn gossip_activity(&self) -> Vec<GossipActivity> {
        self.marks
            .windows(2)
            .map(|pair| {
                let (phase, started, before, _) = pair[0];
                let (_, ended, after, running) = pair[1];
                let seconds = ended.duration_since(started).as_secs_f64().max(0.001);
                let per_node_s = |i: usize| {
                    after[i].saturating_sub(before[i]) as f64 / seconds / running.max(1) as f64
                };
                GossipActivity {
                    phase,
                    seconds,
                    membership_publishes_per_node_s: per_node_s(0),
                    directory_publishes_per_node_s: per_node_s(1),
                    suspicions_per_s: after[2].saturating_sub(before[2]) as f64 / seconds,
                }
            })
            .collect()
    }

    /// The fleet's view of its membership now, `at` since the last start.
    fn join_sample(&self, members: usize, at: Duration) -> JoinSample {
        let mut sample = JoinSample {
            at_ms: millis(at),
            alive_min: usize::MAX,
            known_min: usize::MAX,
            ..JoinSample::default()
        };
        for node in self.nodes.iter().flatten() {
            let alive = node.alive_peers();
            let known = node.known_peers();
            sample.alive_min = sample.alive_min.min(alive);
            sample.known_min = sample.known_min.min(known);
            if alive + 1 >= members {
                sample.converged += 1;
            } else if known + 1 >= members {
                sample.holding_down += 1;
            }
        }
        sample
    }

    fn converged(&self, members: usize) -> bool {
        self.nodes
            .iter()
            .flatten()
            .all(|node| node.alive_peers() + 1 >= members)
    }

    /// How many alive peers each running node sees.
    fn peers_seen(&self) -> Vec<usize> {
        self.nodes
            .iter()
            .flatten()
            .map(HollowNode::alive_peers)
            .collect()
    }

    /// How many running nodes see every member alive.
    fn seeing_everyone(&self, members: usize) -> usize {
        self.nodes
            .iter()
            .flatten()
            .filter(|node| node.alive_peers() + 1 >= members)
            .count()
    }

    /// Replicas running on the nodes that are up. A stopped node's
    /// runtime is gone with it, whatever it last ran.
    async fn running(&self) -> usize {
        let mut running = 0;
        for node in self.nodes.iter().flatten() {
            running += node.grill.running().await;
        }
        running
    }
}

fn alive_names(
    nodes: &[reliaburger::bun::agent::NodeStatus],
) -> std::collections::BTreeSet<String> {
    nodes
        .iter()
        .filter(|node| node.state == "alive")
        .map(|node| node.node_id.clone())
        .collect()
}

/// Run one fleet and measure it. Never panics on a slow cluster: whatever
/// didn't happen in time is `None` in the report, and the caller decides.
async fn run_fleet(plan: FleetPlan) -> FleetReport {
    // Bun's diagnostics go through a writer thread, as in `bun` itself, so
    // a slow log file can't stall the fleet's runtime (#2592).
    reliaburger::diag::start().unwrap();
    let mut report = FleetReport {
        plan: Some(plan.clone()),
        host: host_name(),
        started_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        ..FleetReport::default()
    };
    // Generous bounds that grow with the fleet: these say "never", not
    // "slow".
    let wait = Duration::from_secs(60) + Duration::from_millis(300 * plan.hollow_nodes as u64);

    let (low, high) = hollow_ports();
    let blocks = hollow::free_blocks(plan.hollow_nodes, low, high);
    if blocks.len() < plan.hollow_nodes {
        report.stopped = Some(format!(
            "only {} free port blocks for {} hollow nodes",
            blocks.len(),
            plan.hollow_nodes
        ));
        return report;
    }

    let council = CouncilProcess::start(plan.council_members);
    let sampler = Sampler::start(council.child.id(), plan.stop_when_overloaded.then(max_load));
    let stop_lag_probe = CancellationToken::new();
    let lag_probe = spawn_lag_probe(sampler.phase(), stop_lag_probe.clone());
    let mut fleet = Fleet {
        marks: Vec::new(),
        nodes: (0..plan.hollow_nodes).map(|_| None).collect(),
        blocks,
        counters: Arc::new(FleetCounters::default()),
        data: tempfile::tempdir().unwrap(),
        seeds: council.seeds(),
        report_interval_secs: plan.report_interval_secs,
    };

    let outcome = measure(&plan, &council, &sampler, &mut fleet, &mut report, wait).await;
    if let Err(reason) = outcome {
        report.stopped = Some(reason);
    }

    fleet.mark("done");
    report.gossip_activity = fleet.gossip_activity();
    sampler.enter("done");
    stop_lag_probe.cancel();
    report.fleet_runtime_lag = lag_probe.await.unwrap_or_default();
    let readings = sampler.finish();
    report.resources = summarise_resources(&readings);
    let probes: Vec<CouncilLine> = council.lines.try_iter().collect();
    report.raft_commit = summarise_probes(&probes, &readings);
    for index in 0..fleet.nodes.len() {
        fleet.stop(index).await;
    }
    council.stop();
    report
}

fn summarise_probes(probes: &[CouncilLine], readings: &[Reading]) -> Vec<PhaseLatency> {
    // A probe belongs to the phase of the last reading before it.
    let phase_at = |at: Instant| -> usize {
        readings
            .iter()
            .take_while(|reading| reading.at <= at)
            .last()
            .map_or(0, |reading| reading.phase)
    };
    PHASES
        .iter()
        .enumerate()
        .filter_map(|(index, name)| {
            let mut samples = Vec::new();
            let mut errors = 0;
            for CouncilLine::Probe(at, latency) in probes {
                if phase_at(*at) != index {
                    continue;
                }
                match latency {
                    Some(ms) => samples.push(*ms),
                    None => errors += 1,
                }
            }
            (samples.len() + errors > 0).then(|| PhaseLatency {
                phase: name,
                latency: Summary::of(samples, errors),
            })
        })
        .collect()
}

fn check_load(sampler: &Sampler) -> Result<(), String> {
    if sampler.overloaded() {
        return Err(format!("host load average went over {}", max_load()));
    }
    Ok(())
}

async fn measure(
    plan: &FleetPlan,
    council: &CouncilProcess,
    sampler: &Sampler,
    fleet: &mut Fleet,
    report: &mut FleetReport,
    wait: Duration,
) -> Result<(), String> {
    let total_members = plan.hollow_nodes + plan.council_members;
    // A baseline of the council with nobody to serve.
    tokio::time::sleep(Duration::from_secs(10)).await;
    check_load(sampler)?;

    sampler.enter("join");
    let started = Instant::now();
    let all: Vec<usize> = (0..plan.hollow_nodes).collect();
    fleet.start(&all, plan.start_parallelism).await?;
    report.start_all_ms = millis(started.elapsed());
    check_load(sampler)?;

    // Both views at once: the council can list everyone well before the
    // last hollow node has heard of the last one, or the other way round.
    fleet.mark("join");
    let joined = Instant::now();
    let mut next_sample = Duration::ZERO;
    while joined.elapsed() < wait
        && (report.gossip_converged_ms.is_none() || report.council_sees_all_ms.is_none())
    {
        if report.gossip_converged_ms.is_none() && fleet.converged(total_members) {
            report.gossip_converged_ms = Some(millis(joined.elapsed()));
        }
        if joined.elapsed() >= next_sample {
            report
                .join_timeline
                .push(fleet.join_sample(total_members, joined.elapsed()));
            next_sample += Duration::from_secs(5);
        }
        if report.council_sees_all_ms.is_none()
            && council
                .nodes()
                .await
                .is_some_and(|nodes| alive_names(&nodes).len() >= total_members)
        {
            report.council_sees_all_ms = Some(millis(joined.elapsed()));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    report.nodes_seeing_everyone = fleet.seeing_everyone(total_members);
    let mut peers = fleet.peers_seen();
    peers.sort_unstable();
    report.peers_seen_min = peers.first().copied().unwrap_or(0);
    report.peers_seen_median = peers.get(peers.len() / 2).copied().unwrap_or(0);
    if let Some(nodes) = council.nodes().await {
        report.council_voters = nodes.iter().filter(|node| node.is_council).count();
        report.hollow_voters = nodes
            .iter()
            .filter(|node| node.is_council && node.node_id.starts_with("hollow-"))
            .count();
    }
    if report.council_sees_all_ms.is_none() {
        return Err("the council never listed every hollow node alive".to_string());
    }
    check_load(sampler)?;

    sampler.enter("deploy");
    fleet.mark("deploy");
    report.replicas = plan.hollow_nodes;
    let web = format!(
        r#"
        [app.hollow-web]
        image = "hollow/web:1"
        replicas = {}

        [app.hollow-web.placement]
        required = ["role=hollow"]
        "#,
        report.replicas
    );
    let big = council.apply_from_outside(vec![web]).await?;
    let Some(apply_ms) = big.first().copied().flatten() else {
        return Err("the big apply failed or timed out".to_string());
    };
    report.apply_ms = Some(apply_ms.round() as u64);
    let applied = Instant::now();
    let view = &*fleet;
    report.first_replica_ms = time_until(wait, Duration::from_millis(50), move || async move {
        view.running().await > 0
    })
    .await
    .map(millis);
    let wanted = report.replicas;
    report.all_replicas_ms = time_until(wait, Duration::from_millis(100), move || async move {
        view.running().await >= wanted
    })
    .await
    .map(|_| millis(applied.elapsed()));
    if report.all_replicas_ms.is_none() {
        return Err(format!(
            "only {} of {wanted} replicas ran",
            fleet.running().await
        ));
    }

    // Twenty small applies, one after another, round robin over the
    // members, for the write path's latency with the fleet attached.
    let smalls = (0..20)
        .map(|app| {
            format!(
                r#"
                [app.hollow-small-{app}]
                image = "hollow/small:1"
                replicas = 2

                [app.hollow-small-{app}.placement]
                required = ["role=hollow"]
                "#
            )
        })
        .collect();
    let timings = council.apply_from_outside(smalls).await?;
    let errors = timings.iter().filter(|timing| timing.is_none()).count();
    report.small_applies = Summary::of(timings.into_iter().flatten().collect(), errors);
    let wanted = report.replicas + 2 * (20 - errors);
    let view = &*fleet;
    if time_until(wait, Duration::from_millis(100), move || async move {
        view.running().await >= wanted
    })
    .await
    .is_none()
    {
        return Err(format!(
            "only {} of {wanted} replicas ran",
            fleet.running().await
        ));
    }
    check_load(sampler)?;

    sampler.enter("steady");
    fleet.mark("steady");
    tokio::time::sleep(Duration::from_secs(plan.steady_secs)).await;
    check_load(sampler)?;

    if plan.churn_fraction > 0.0 {
        sampler.enter("churn");
        fleet.mark("churn");
        report.churn = Some(churn(plan, council, fleet, wanted, wait).await);
    }
    Ok(())
}

async fn churn(
    plan: &FleetPlan,
    council: &CouncilProcess,
    fleet: &mut Fleet,
    wanted: usize,
    wait: Duration,
) -> ChurnReport {
    let count = ((plan.hollow_nodes as f64 * plan.churn_fraction).round() as usize).max(1);
    // Every n-th node, so the stopped ones aren't all from one start batch.
    let step = plan.hollow_nodes / count;
    let victims: Vec<usize> = (0..count).map(|n| n * step).collect();
    let names: Vec<String> = victims.iter().map(|index| hollow_name(*index)).collect();
    let mut churn = ChurnReport {
        stopped_nodes: count,
        ..ChurnReport::default()
    };
    let stopped = Instant::now();
    for index in &victims {
        churn.replicas_lost += fleet.stop(*index).await;
    }
    let mut detection = DetectionReport {
        stop_ms: millis(stopped.elapsed()),
        ..DetectionReport::default()
    };
    let rumours_before = fleet.rumour_totals();
    detection.observers = rumours_before.nodes;
    let watch = FleetDetectionWatch::start(fleet.rosters(), &names, stopped);

    // The council's view and the replicas, polled together, until the
    // council lists every stopped node dead or the wait runs out (#2605).
    let mut council_not_alive: Vec<Option<Duration>> = vec![None; count];
    let mut council_dead: Vec<Option<Duration>> = vec![None; count];
    let mut rumours_at_detection = None;
    loop {
        if let Some(nodes) = council.nodes().await {
            let now = stopped.elapsed();
            let states: std::collections::HashMap<&str, &str> = nodes
                .iter()
                .map(|node| (node.node_id.as_str(), node.state.as_str()))
                .collect();
            for (index, name) in names.iter().enumerate() {
                let state = states.get(name.as_str()).copied();
                if state != Some("alive") {
                    council_not_alive[index].get_or_insert(now);
                }
                if matches!(state, Some("dead" | "left")) {
                    council_dead[index].get_or_insert(now);
                }
            }
        }
        if churn.detected_ms.is_none() && council_not_alive.iter().all(Option::is_some) {
            churn.detected_ms = Some(millis(stopped.elapsed()));
            rumours_at_detection = Some(fleet.rumour_totals());
        }
        if churn.rescheduled_ms.is_none() && fleet.running().await >= wanted {
            churn.rescheduled_ms = Some(millis(stopped.elapsed()));
        }
        let all_dead = council_dead.iter().all(Option::is_some);
        if (all_dead && churn.rescheduled_ms.is_some()) || stopped.elapsed() > wait {
            break;
        }
        tokio::time::sleep(DETECTION_SAMPLE).await;
    }
    let milestones = watch.finish();
    let ms = |times: &[Option<Duration>]| {
        Summary::of(
            times
                .iter()
                .flatten()
                .map(|t| t.as_secs_f64() * 1000.0)
                .collect(),
            times.iter().filter(|t| t.is_none()).count(),
        )
    };
    detection.fleet_first_down = ms(&milestones.some_down);
    detection.fleet_first_dead = ms(&milestones.some_dead);
    detection.fleet_half_down = ms(&milestones.half_down);
    detection.fleet_all_down = ms(&milestones.all_down);
    detection.council_not_alive = ms(&council_not_alive);
    detection.council_dead = ms(&council_dead);
    let last = stopped.elapsed();
    let reached = |times: &[Option<Duration>], at: Duration| {
        times.iter().flatten().filter(|t| **t <= at).count()
    };
    detection.timeline = (0..=last.as_secs())
        .map(|second| {
            let at = Duration::from_secs(second);
            DetectionSample {
                at_ms: second * 1000,
                fleet_some_down: reached(&milestones.some_down, at),
                fleet_some_dead: reached(&milestones.some_dead, at),
                fleet_half_down: reached(&milestones.half_down, at),
                fleet_all_down: reached(&milestones.all_down, at),
                council_not_alive: reached(&council_not_alive, at),
                council_dead: reached(&council_dead, at),
            }
        })
        .collect();
    detection.rumour_queue =
        rumours_at_detection.map(|after| RumourQueueReport::between(rumours_before, after));
    churn.detection = Some(detection);

    let restarted = Instant::now();
    if fleet.start(&victims, plan.start_parallelism).await.is_err() {
        return churn;
    }
    let names = &names;
    churn.rejoined_ms = time_until(wait, Duration::from_millis(500), move || async move {
        council.nodes().await.is_some_and(|nodes| {
            let alive = alive_names(&nodes);
            names.iter().all(|name| alive.contains(name))
        })
    })
    .await
    .map(|_| millis(restarted.elapsed()));
    churn
}

/// How often detection is sampled, in the fleet and at the council.
const DETECTION_SAMPLE: Duration = Duration::from_millis(500);

/// Per stopped node, when each fleet milestone first held.
#[derive(Debug, Default)]
struct FleetMilestones {
    some_down: Vec<Option<Duration>>,
    some_dead: Vec<Option<Duration>>,
    half_down: Vec<Option<Duration>>,
    all_down: Vec<Option<Duration>>,
}

/// Watches every running hollow node's roster for the stopped nodes, on a
/// thread of its own: a scan of a thousand rosters of a thousand members
/// takes milliseconds, which the fleet's runtime shouldn't pay (#2605).
struct FleetDetectionWatch {
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<FleetMilestones>,
}

type Roster =
    tokio::sync::watch::Receiver<Vec<reliaburger::mustard::membership::MembershipSnapshot>>;

impl FleetDetectionWatch {
    fn start(rosters: Vec<Roster>, victims: &[String], since: Instant) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let index: std::collections::HashMap<String, usize> = victims
            .iter()
            .enumerate()
            .map(|(i, name)| (name.clone(), i))
            .collect();
        let count = victims.len();
        let handle = std::thread::spawn(move || {
            let mut milestones = FleetMilestones {
                some_down: vec![None; count],
                some_dead: vec![None; count],
                half_down: vec![None; count],
                all_down: vec![None; count],
            };
            let observers = rosters.len().max(1);
            while !thread_stop.load(Ordering::Relaxed) {
                let mut down = vec![0usize; count];
                let mut dead = vec![0usize; count];
                for roster in &rosters {
                    // One borrow at a time, released before the next.
                    let members = roster.borrow();
                    for member in members.iter() {
                        let Some(&i) = index.get(&member.node_id.0) else {
                            continue;
                        };
                        if member.state != NodeState::Alive {
                            down[i] += 1;
                        }
                        if member.state.is_down() {
                            dead[i] += 1;
                        }
                    }
                }
                let now = since.elapsed();
                for i in 0..count {
                    if down[i] > 0 {
                        milestones.some_down[i].get_or_insert(now);
                    }
                    if dead[i] > 0 {
                        milestones.some_dead[i].get_or_insert(now);
                    }
                    if down[i] * 2 >= observers {
                        milestones.half_down[i].get_or_insert(now);
                    }
                    if down[i] >= observers {
                        milestones.all_down[i].get_or_insert(now);
                    }
                }
                std::thread::sleep(DETECTION_SAMPLE);
            }
            milestones
        });
        Self { stop, handle }
    }

    fn finish(self) -> FleetMilestones {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().unwrap()
    }
}

#[test]
fn cpu_time_parses_every_ps_format() {
    assert_eq!(parse_cpu_time("0:01.50"), Some(1.5));
    assert_eq!(parse_cpu_time("12:03.00"), Some(723.0));
    assert_eq!(parse_cpu_time("01:02:03"), Some(3723.0));
    assert_eq!(parse_cpu_time("1-00:00:01"), Some(86_401.0));
    assert_eq!(parse_cpu_time("soon"), None);
}

#[test]
fn client_apply_lines_parse_in_order_with_failures_as_none() {
    let stdout = "running 1 test\n\
        test hollow_api_client ... hollow-apply 1500\n\
        hollow-apply-error timed out\n\
        hollow-apply 20250\n\
        ok\n";
    assert_eq!(parse_applies(stdout), [Some(1.5), None, Some(20.25)]);
}

#[test]
fn summary_percentiles_take_the_nearest_rank() {
    let summary = Summary::of((1..=100).map(f64::from).collect(), 2);
    assert_eq!(summary.count, 100);
    assert_eq!(summary.errors, 2);
    assert_eq!(summary.p50, Some(50.0));
    assert_eq!(summary.p99, Some(99.0));
    assert_eq!(summary.max, Some(100.0));
    assert_eq!(Summary::of(Vec::new(), 0).p50, None);
}
